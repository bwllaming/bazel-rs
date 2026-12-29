//! A deliberately small native analysis/execution pipeline, not Skyframe.
use crate::action::{self, Action};
use crate::analysis::{self, DependencyTarget};
pub use crate::config_registry::ConfiguredTargetKey;
use crate::config_registry::{Configurations, ExecPlatform};
use crate::configuration::{ConfigId, Configuration, LabelParser, SettingValue};
use crate::configured_attributes::{self, ConfigMatching};
use crate::ignored::IgnoredSubdirectories;
use crate::label::{Label, PackageId};
pub use crate::output_group_info::OutputSelection;
use crate::package::{self, Package, Rule, RuleKind};
use crate::package_specification::{self, GroupNode};
use crate::platforms::{ConstraintSettingInfo, ConstraintValueInfo, PlatformInfo};
use crate::repository::RepositorySet;
use crate::repository_budget::HostBudget;
use crate::request::PlannedRequest;
use crate::scheduler::{self, Dependency, PlannedAction};
use crate::shared_path::SharedPath;
use crate::starlark_options::{BuildSettingInfo, LoadedTarget, SettingType};
use crate::starlark_types::{File, FileData};
use crate::toolchains::{
    DeclaredToolchainInfo, RegisteredToolchains, ToolchainContextKey, ToolchainTypeInfo,
    ToolchainTypeRequirement, UnloadedToolchainContext,
};
use crate::visibility::Visibility;
use crate::workspace;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

mod affected_scope;
mod alloc_report;
pub mod aquery;
mod aquery_test;
mod aspect_plan;
mod compatibility;
pub mod cquery;
mod cquery_presentation;
mod delta;
mod dry_map;
mod eval;
mod genquery;
mod incremental;
mod keep_going;
mod lowering;
mod native_results;
mod order_audit;
mod parallel;
mod pattern_pool;
mod prepare;
pub mod query;
pub(crate) mod query_attrs;
pub mod root_checkpoint;
mod split;
mod starlark_doc_extract;
mod string_census;
mod sweep;
mod target_views;

/// `BAZEL_RS_ANALYSIS_ORDER` is this binary's default (docs/EVALUATOR.md
/// "Genuine parity, task C"; `false` for an invalid value): otherwise
/// (`genuine` asked of an exact binary) analysis snapshots are neither read
/// nor saved — a snapshot keeps its binary's default console order.
pub(crate) fn analysis_order_is_default() -> bool {
    eval::order_is_default()
}

/// A planned artifact. Its data is shared by its copies (MEM4): the
/// planner holds one artifact in many places — a target's files to build
/// (`dry`), the declared map, the artifact index, the dependency views, the
/// runfiles mappings of every executable and the top-level request — and a
/// copy is one reference count.
#[derive(Clone)]
struct Artifact(Arc<ArtifactData>);

impl std::ops::Deref for Artifact {
    type Target = ArtifactData;

    fn deref(&self) -> &ArtifactData {
        &self.0
    }
}

// The derived format of the artifact's fields (`Artifact { real: .. }`).
impl std::fmt::Debug for Artifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let data = &*self.0;
        f.debug_struct("Artifact")
            .field("real", &data.real)
            .field("exec", &data.exec)
            .field("producer", &data.producer)
            .field("owner", &data.owner)
            .field("directory", &data.directory)
            .field("constant_metadata", &data.constant_metadata)
            .field("file", &data.file)
            .finish()
    }
}

/// The fields of an [`Artifact`].
#[derive(Clone)]
struct ArtifactData {
    real: SharedPath,
    exec: SharedPath,
    /// The producing action's id (interned, mem4: every output of an
    /// action names it) and the output's index.
    producer: Option<(crate::interner::IStr, usize)>,
    /// The owning label (interned, mem4: every artifact of a target names
    /// it).
    owner: crate::interner::IStr,
    /// A source artifact (no producer) whose `owner` is the canonical label
    /// of an external repository's file (`Label::parse_canonical` succeeds
    /// with a non-empty repository): computed once at construction for
    /// [`planted`] and the File's short path, which tested every input of
    /// every action again.
    external: bool,
    /// A tree artifact (declared directory).
    directory: bool,
    /// A constant-metadata artifact (Artifact.isConstantMetadata): its
    /// digest is excluded from consumer action keys — the volatile
    /// workspace status file and the volatile build-info files
    /// (N63, docs/WORKSPACE_STATUS.md).
    constant_metadata: bool,
    /// The artifact's File, computed once by [`Artifact::new`] (W1a,
    /// PLAN-L1 §2.1) from `exec`, the producer's presence, `owner` and
    /// `directory` — clones share it; a workspace status artifact's is the
    /// status File itself ([`Artifact::workspace_status`]). It is fixed at
    /// construction: a staged tool runfile (commit_custom_target) rewrites
    /// only `exec` to its runfiles-tree destination and keeps the staged
    /// artifact's File; plan_action compares such copies on their fields.
    file: File,
}

impl Artifact {
    /// An already-validated analysis File without an execution producer. Reuse
    /// its identity instead of computing and discarding a second File value.
    fn semantic(file: &File) -> Self {
        let exec = SharedPath::from(file.path.as_str());
        Self(Arc::new(ArtifactData {
            real: exec.clone(),
            exec,
            producer: None,
            external: external_owner(&file.owner),
            owner: file.owner.clone(),
            directory: file.is_directory,
            constant_metadata: false,
            file: file.clone(),
        }))
    }

    fn new(
        real: PathBuf,
        exec: PathBuf,
        producer: Option<(String, usize)>,
        owner: impl Into<crate::interner::IStr>,
        directory: bool,
        constant_metadata: bool,
    ) -> Self {
        let owner = owner.into();
        let external = producer.is_none() && external_owner(&owner);
        let file = Self::compute_file(&exec, producer.is_some(), external, &owner, directory);
        Self(Arc::new(ArtifactData {
            real: real.into(),
            exec: exec.into(),
            producer: producer.map(|(id, index)| (id.into(), index)),
            external,
            owner,
            directory,
            constant_metadata,
            file,
        }))
    }

    /// A workspace status artifact (BazelWorkspaceStatusModule.java:280-281):
    /// `bazel-out/<name>` in the build-data root, owned by no target, planned
    /// (`producer`: the status node of an executing build) or bare (the
    /// --nobuild artifact no action produces). Its File is the status File
    /// ctx.info_file / ctx.version_file hold
    /// (crate::analysis_runtime::workspace_status_file: short_path `<name>`,
    /// a derived File, root `bazel-out`) in both cases, so the File a
    /// consumer reaches through a dependency's files (DefaultInfo,
    /// ctx.files, Target.files — the view hands out Artifact Files) equals
    /// its own ctx.info_file, as in Bazel. [`Artifact::compute_file`] cannot
    /// give it: the path lies below no configuration's output root (it
    /// would be the short path too) and a bare artifact has no producer (it
    /// would be a source).
    fn workspace_status(
        name: &str,
        producer: Option<(String, usize)>,
        constant_metadata: bool,
    ) -> Self {
        // W0-A work counter: one File per Artifact, as Artifact::new.
        crate::plan_timings::note_artifact_file();
        let file = crate::analysis_runtime::workspace_status_file(name);
        let exec = SharedPath::from(file.path.as_str());
        Self(Arc::new(ArtifactData {
            real: exec.clone(),
            exec,
            external: producer.is_none() && external_owner(&file.owner),
            producer: producer.map(|(id, index)| (id.into(), index)),
            owner: file.owner.clone(),
            directory: file.is_directory,
            constant_metadata,
            file,
        }))
    }

    /// The File of an artifact at `exec` (the algorithm `file()` ran on
    /// every call before W1a).
    fn compute_file(
        exec_path: &Path,
        generated: bool,
        external: bool,
        owner: &crate::interner::IStr,
        directory: bool,
    ) -> File {
        // W0-A work counter: one File computed (a source owner's label
        // parsing dominates it; since W1a once per Artifact, `file()` only
        // clones the cache).
        crate::plan_timings::note_artifact_file();
        let exec = exec_path.to_string_lossy();
        // External short paths are metadata, never filesystem lookup paths.
        let short_path = if generated {
            // A generated file is relative to its configuration's output
            // root, and its short path follows the one rule of every
            // generated File, whoever owns it (the declared File of a
            // rule's output is the same File; review F2 of d2fd11c).
            let relative =
                crate::label::split_generated_root(&exec).map_or(&*exec, |(_, relative)| relative);
            crate::label::generated_short_path(relative)
        } else if external {
            exec_path
                .strip_prefix("external")
                .map(|path| PathBuf::from("..").join(path))
                .unwrap_or_else(|_| exec_path.to_path_buf())
                .to_string_lossy()
                .into_owned()
        } else {
            exec.clone().into_owned()
        };
        File::new(FileData {
            is_directory: directory,
            is_symlink: false,
            path: exec.into_owned(),
            short_path,
            owner: owner.clone(),
            is_source: !generated,
        })
    }

    fn file(&self) -> File {
        self.file.clone()
    }

    /// The artifact with its producer's action `id` (the output index
    /// kept): a shared output's loser's artifact names the winner's action
    /// (output_artifact's `first`).
    fn with_producer_id(&self, id: &str) -> Self {
        let mut artifact = self.clone();
        if let Some((producer, _)) = artifact.make_mut().producer.as_mut() {
            *producer = id.to_owned().into();
        }
        artifact
    }

    /// The class of its producer: a generated artifact's output index (its
    /// exec path the rest), `None` for a source. Two artifacts at one exec
    /// path of one class are one input whatever action id names their
    /// producer: a shared action's registrants' own ids (the merge's
    /// winner is decided by plan order, not by which id a reader saw).
    pub(super) fn producer_class(&self) -> Option<usize> {
        self.producer.as_ref().map(|(_, index)| *index)
    }

    /// This artifact's data, to change (copied first when shared).
    fn make_mut(&mut self) -> &mut ArtifactData {
        Arc::make_mut(&mut self.0)
    }

    /// The artifact as an unresolved symlink artifact
    /// (ctx.actions.declare_symlink) when `symlink`: its File is the
    /// declared symlink File.
    fn with_symlink(mut self, symlink: bool) -> Self {
        if symlink {
            let file = File::new(FileData {
                is_symlink: true,
                ..self.file.clone().into_data()
            });
            self.make_mut().file = file;
        }
        self
    }
}

/// A configured target's artifacts (its files to build), shared: the
/// planned `dry` lists, their delegation copies and the dependency views
/// hold one list (W1a).
type Artifacts = Arc<Vec<Artifact>>;
/// Declared generated artifacts by configuration and execution path.
/// The client environment inherited action variables resolve against
/// (read once per build on first need, crate::action_env).
type ClientEnvironment = std::sync::OnceLock<Arc<BTreeMap<String, std::ffi::OsString>>>;
/// Declared generated artifacts by configuration and execution path.
#[derive(Default)]
struct Declared {
    /// Hashed by [`DeclaredKey::new`] (lookups only, never iterated).
    entries: hashbrown::HashTable<(DeclaredKey, Artifact)>,
    /// The keys declared since the last drain (S3, eval pass 2: the
    /// results read off the coordinator mirror them).
    journal: Option<std::sync::Mutex<Vec<DeclaredKey>>>,
}

/// A key of [`Declared`]: a configuration and an execution path, with its
/// hash (the path's [`parallel::path_hash`] mixed with the configuration's
/// digest), computed once — on the analysis worker for a commit delta.
#[derive(Clone)]
struct DeclaredKey {
    hash: u64,
    config: ConfigId,
    path: PathBuf,
}

impl DeclaredKey {
    fn new(config: ConfigId, path: PathBuf) -> Self {
        let hash = declared_hash(config, parallel::path_hash(&path));
        Self { hash, config, path }
    }

    fn matches(&self, config: ConfigId, path: &Path) -> bool {
        self.config == config && self.path == path
    }
}

/// Rendered as the `(config, path)` tuple it stands for.
impl std::fmt::Debug for DeclaredKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (&self.config, &self.path).fmt(f)
    }
}

/// [`DeclaredKey`]'s hash of a path hashed as `path` in `config` (a
/// SHA-256 digest: its first word is as good as any).
fn declared_hash(config: ConfigId, path: u64) -> u64 {
    let bytes = config.bytes();
    let word = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    path ^ word
}

impl Declared {
    /// The declared artifact of `path` in `config`.
    fn get(&self, config: ConfigId, path: &Path) -> Option<&Artifact> {
        let hash = declared_hash(config, parallel::path_hash(path));
        self.entries
            .find(hash, |(key, _)| key.matches(config, path))
            .map(|(_, artifact)| artifact)
    }

    /// `--keep_going` (a frozen walk's withdrawal): drop the declaration
    /// of `path` in `config` (not journaled: the published copy only).
    fn remove(&mut self, config: ConfigId, path: &Path) {
        let hash = declared_hash(config, parallel::path_hash(path));
        if let Ok(entry) = self
            .entries
            .find_entry(hash, |(key, _)| key.matches(config, path))
        {
            entry.remove();
        }
    }

    /// Declare `artifact` at `path` in `config`, replacing a declaration.
    fn insert(&mut self, config: ConfigId, path: PathBuf, artifact: Artifact) {
        self.put(DeclaredKey::new(config, path), artifact, true);
    }

    /// Declare `artifact` at `path` in `config` unless it is declared.
    fn insert_absent(&mut self, config: ConfigId, path: PathBuf, artifact: Artifact) {
        self.put(DeclaredKey::new(config, path), artifact, false);
    }

    /// Declare `artifact` at `key` (`replace`: replacing a declaration,
    /// else kept when present).
    fn put(&mut self, key: DeclaredKey, artifact: Artifact, replace: bool) {
        if let Some(journal) = &mut self.journal {
            journal
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .push(key.clone());
        }
        match self.entries.entry(
            key.hash,
            |(known, _)| known.matches(key.config, &key.path),
            |(known, _)| known.hash,
        ) {
            hashbrown::hash_table::Entry::Occupied(mut entry) => {
                if replace {
                    entry.get_mut().1 = artifact;
                }
            }
            hashbrown::hash_table::Entry::Vacant(entry) => {
                entry.insert((key, artifact));
            }
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    /// Room for `additional` more declarations.
    fn reserve(&mut self, additional: usize) {
        self.entries.reserve(additional, |(key, _)| key.hash);
    }
}
/// A lookup-only map by configured target key (never iterated where the
/// order is observed).
type KeyMap<V> = crate::fast_hash::FxHashMap<ConfiguredTargetKey, V>;
use dry_map::DryMap;
type ResolvedInputs = Vec<Artifact>;

/// One shared copy of each distinct transitive repository closure
/// (`PreparedTarget::transitive`, `ActionPlanning::repositories`): most
/// configured targets' closures are equal (~/code `aquery 'kind("cc_.*",
/// //src/...)'`: 224k targets' sets held 257 MB). Kept for the process.
fn intern_repositories(set: BTreeSet<String>) -> Arc<BTreeSet<String>> {
    const SHARDS: usize = 64;
    type Shard = std::sync::Mutex<crate::fast_hash::FxHashSet<Arc<BTreeSet<String>>>>;
    static INTERNED: std::sync::LazyLock<Box<[Shard]>> =
        std::sync::LazyLock::new(|| (0..SHARDS).map(|_| Default::default()).collect());
    let hash = {
        use std::hash::BuildHasher;
        crate::fast_hash::FxBuildHasher::default().hash_one(&set)
    };
    let mut shard = INTERNED[crate::fast_hash::shard_of(hash, SHARDS)]
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(known) = shard.get(&set) {
        return Arc::clone(known);
    }
    let set = Arc::new(set);
    shard.insert(Arc::clone(&set));
    set
}
/// [`Engine`]'s `action_executions`.
type ActionExecutions = crate::fast_hash::FxHashMap<String, crate::exec_groups::ActionExecution>;

/// The identity key of a configured target's one shared `Target` value
/// (N55): the label and the configuration Bazel keys the configured target
/// by — `None` is the null configuration of a source file or package group
/// (one InputFileConfiguredTarget/PackageGroupConfiguredTarget per label
/// serves every consumer, InputFileConfiguredTarget.java:36-41,
/// PackageGroup.java:166-168), `Some` the post-delegation
/// configuration of a rule, alias or output-file edge.
type TargetIdentityKey = (Label, Option<ConfigId>);

/// The one shared `Target` value of each configured target (N55), by
/// [`TargetIdentityKey`] (lookups only: a hash map, filled in bulk when a
/// frozen walk's memos move back, `Engine::apply_memos`).
type TargetIdentities =
    crate::fast_hash::FxHashMap<TargetIdentityKey, std::sync::Arc<crate::starlark_types::Target>>;

/// The one shared `Target` value of each aspect-configured target (N58):
/// keyed by the base configured target's label, its configuration and the
/// applied aspects' identities.
type AspectTargetIdentities =
    BTreeMap<(Label, Option<ConfigId>, Vec<String>), std::sync::Arc<crate::starlark_types::Target>>;

#[derive(Clone)]
enum Target {
    Rule(Arc<Rule>),
    Output(Arc<Rule>, String),
    Source(PathBuf),
}

/// Phase-2 state of a build (action planning, plan order): dry
/// artifacts, the Starlark providers of analyzed targets and the planned
/// actions. `done` counts the planned entries of the build's plan.
#[derive(Default)]
struct ActionPlanning {
    /// T3: the committed targets' results the frozen walks read, kept
    /// from one walk to the next (each walk adds what was committed since,
    /// instead of copying every result again).
    walk_results: Option<Arc<parallel::PlannedResults>>,
    /// The sweep (task A): the provisional reads found canonical at a
    /// merge, by their artifact's identity (each kept: canonical entries
    /// never change, so they stay valid for every later reader).
    canonical_reads: sweep::CanonicalReads,
    dry: DryMap,
    custom_providers: KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>,
    /// Returned declared-provider names per analyzed rule (Target debugPrint).
    provider_keys: KeyMap<Vec<String>>,
    /// RunfilesProvider/FilesToRunProvider of analyzed rule targets
    /// (docs/RUNFILES.md); file targets and other native rules have none.
    runfiles_info: KeyMap<Arc<crate::runfiles::TargetRunfiles>>,
    /// The build's one File -> Artifact resolver (W1b, PLAN-L1 §2.1): the
    /// role of Bazel's Artifact identity (actions/Artifact.java:677-702),
    /// so an action input, a DefaultInfo file or a runfile resolves to its
    /// producer however the File reached the consumer — a provider field, a
    /// closure, a held Target — as in Bazel, which never enumerates
    /// provider files. Every File is registered once, before any consumer
    /// can see it ([`register_artifact`]): a source when its view is first
    /// built or a native rule takes it as an input, a generated file at its
    /// producer's commit. The workspace status files (owned by no target)
    /// are registered by [`Engine::ensure_workspace_status`] on first need:
    /// an action input or DefaultInfo file of a committing target, or any
    /// other lookup that reaches one ([`Engine::indexed_artifact`]: a
    /// runfiles tree, an output group, an aspect's outputs) — so a status
    /// File never fails to resolve, whichever targets the build has. One
    /// producer per output path (register_output) and one label per source
    /// path make it a function of the File.
    artifact_index: ArtifactIndex,
    declared: Declared,
    /// Output path -> its producer (register_output): the owning
    /// action-lookup key and, for a Starlark action, the action's id and
    /// owner-independent key (crate::shared_actions).
    producers: Producers,
    nodes: lowering::PlannedNodes,
    /// Every source input of every action, before execroot planting drops
    /// main-repository inputs under ignored top-level entries.
    source_inputs: BTreeMap<String, SourceInputs>,
    /// The shared input group of each tool runfiles tree an action of this
    /// build used, by the tree's identity (PA-1,
    /// crate::analysis_runtime::ToolRunfilesTree::identity), with the tree
    /// it was expanded from: expanded once, held by every action that uses
    /// the tool. Holding the tree keeps it the one the analysis memo hands
    /// out for the rest of planning (computed once per build) and lets a
    /// hit check, in debug builds, that the identity's content is the one
    /// expanded. In-process only: identities are never persisted. Filled
    /// once by whoever needs it first, the coordinator or a worker building
    /// a commit delta (S1, [`delta::SingleFlight`]).
    input_groups: Arc<delta::InputGroups>,
    /// The shared inputs of the build's memoized depset walks, by the
    /// walk's address ([`SharedInputs`]; each entry holds its walk).
    input_memos: Arc<delta::InputMemos>,
    /// Actions whose tool runfiles trees are listed in the action instead
    /// (the groups could not stay shared, crate::scheduler::groups_apart):
    /// reported by PERF-GROUPS.
    listed_tree_actions: usize,
    /// Requested keys delegating to the key a rule transition analyzed them
    /// under (Engine::rule_delegations), waiting for that key to be planned
    /// (flush_delegations).
    delegations: Vec<(ConfiguredTargetKey, ConfiguredTargetKey)>,
    /// The size of Engine::rule_delegations at the last scan for new
    /// delegations (Engine::flush_delegations).
    delegations_scanned: usize,
    /// The requested keys of the delegations flushed so far, in flush
    /// order, until the P3 pipeline takes them (its readiness wake-ups).
    delegated_keys: Vec<ConfiguredTargetKey>,
    /// The framework OutputGroupInfo of native rule targets (custom rules
    /// carry theirs in custom_providers), built once per configured target
    /// (the end of an alias chain) so every dependent sees one instance.
    native_output_groups: BTreeMap<ConfiguredTargetKey, starlark::values::OwnedFrozenValue>,
    /// The `_validation` set RuleConfiguredTargetBuilder propagated to each
    /// native rule target from its attribute prerequisites: one node
    /// composed of theirs (crate::output_group_info::compose_validation,
    /// W1c), present only when non-empty
    /// (analysis::transitive_validation is the Starlark-rule path; custom
    /// rules' groups live in their providers).
    validation: BTreeMap<ConfiguredTargetKey, crate::starlark_types::Depset>,
    done: usize,
    /// The client environment inherited action variables resolve against,
    /// read once per build on first need (crate::action_env); shared with
    /// the analysis workers building commit deltas (S1).
    client_environment: Arc<ClientEnvironment>,
    /// The client environment this build's workspace status computed
    /// against (N63 follow-up 2): captured by ensure_workspace_status so
    /// a test can inject a per-build environment deterministically.
    status_client_environment: ClientEnvironment,
    /// The repositories of the packages each configured target transitively
    /// depends on, itself included (RuleContext.getTransitivePackagesForRunfileRepoMappingManifest,
    /// N23f): per configured target key, since select() can choose
    /// different dependencies in different configurations.
    repositories: KeyMap<Arc<BTreeSet<String>>>,
    /// The runfiles support nodes of each configured target with runfiles
    /// support (N23f, Engine::plan_runfiles_support).
    runfiles_nodes: BTreeMap<ConfiguredTargetKey, RunfilesNodes>,
    /// The providers each aspect application returned (N58), keyed per
    /// aspect like Bazel's AspectKey (crate::aspects).
    aspect_providers: BTreeMap<
        crate::aspects::AspectApplicationKey,
        BTreeMap<String, starlark::values::OwnedFrozenValue>,
    >,
    /// The one shared `Target` value of each aspect-configured target (N58,
    /// N55): the base configured target with a set of aspects merged in
    /// (MergedConfiguredTarget), one per (label, configuration, aspects).
    aspect_target_identities: BTreeMap<
        (Label, Option<ConfigId>, Vec<String>),
        std::sync::Arc<crate::starlark_types::Target>,
    >,
    /// The workspace status of this build (N63): the computed
    /// BazelWorkspaceStatusAction outputs and the planned system node's
    /// artifacts. Computed exactly once per executing invocation
    /// (std::sync::OnceLock in Engine::workspace_status_once) and planned
    /// once per build that executes — Bazel adds both status artifacts to
    /// artifactsToBuild unconditionally (BuildView.createResult
    /// :647-650,675), so the status action runs on every build/test/run
    /// that reaches execution, whether or not any target consumes it.
    workspace_status: Option<WorkspaceStatusPlan>,
    /// The one shared `Target` value of each dependency edge's configured
    /// target (N55): allocated once and referenced by every consumer's
    /// `ctx.attr`, every provider that stores it and every depset snapshot
    /// — Bazel's one ConfiguredTarget instance per label and configuration
    /// (skyframe/ConfiguredTargetKey.java:60; AbstractConfiguredTarget
    /// identity equality), keyed as Bazel keys it: a rule or alias edge by
    /// its label and POST-DELEGATION configuration (two edges whose
    /// pre-transition configurations converge through the same Starlark
    /// rule transition delegate to one key,
    /// analysis/producers/TargetAndConfigurationProducer.java:244-251),
    /// a source file or package group by its label and NO configuration
    /// (`isConfigurable()` false, InputFile.java:88-90,
    /// PackageGroup.java:166-168: one InputFileConfiguredTarget or
    /// PackageGroupConfiguredTarget per label serves every consumer), an
    /// output file by the generating rule's configuration. An alias edge
    /// and an exec-configured rule edge are their own keys, hence their
    /// own instances.
    target_identities: TargetIdentities,
    /// The memoized dependency view of each dependency edge key (W1a,
    /// PLAN-L1 §2.1; Engine::plan_dependency_view).
    views: DependencyViews,
}

/// The dependency views of a build, keyed like the edge that requested
/// them: the requested label in the edge's configuration.
type DependencyViews = crate::fast_hash::FxHashMap<ConfiguredTargetKey, DependencyTarget>;

/// What a dependency view reads of the planning state
/// ([`Engine::dependency_view_in`]).
#[derive(Clone, Copy)]
struct ViewReads<'r> {
    configured: &'r ConfiguredNodes,
    reads: &'r dyn PlanReads,
}

/// What a prepare reads of the targets planned so far (their committed
/// results): the planning state's maps ([`MapReads`]), or (S3, eval pass
/// 2) the results a prepare off the coordinator reads concurrently with
/// the commits ([`parallel::PlannedResults`]).
trait PlanReads: Sync {
    fn dry(&self, key: &ConfiguredTargetKey) -> Option<Artifacts>;
    fn providers(
        &self,
        key: &ConfiguredTargetKey,
    ) -> Option<BTreeMap<String, starlark::values::OwnedFrozenValue>>;
    fn provider(
        &self,
        key: &ConfiguredTargetKey,
        id: &str,
    ) -> Option<starlark::values::OwnedFrozenValue>;
    fn provider_keys(&self, key: &ConfiguredTargetKey) -> Option<Vec<String>>;
    fn runfiles_info(
        &self,
        key: &ConfiguredTargetKey,
    ) -> Option<Arc<crate::runfiles::TargetRunfiles>>;
    fn declared(&self, config: ConfigId, path: &Path) -> Option<Artifact>;
    fn validation(&self, key: &ConfiguredTargetKey) -> Option<crate::starlark_types::Depset>;
    fn repositories(&self, key: &ConfiguredTargetKey) -> Option<Arc<BTreeSet<String>>>;
}

/// [`PlanReads`] over the planning state's maps (each borrowed apart: the
/// callers hold the others mutably). A map not given reads as empty.
#[derive(Clone, Copy, Default)]
struct MapReads<'r> {
    dry: Option<&'r KeyMap<Artifacts>>,
    custom_providers: Option<&'r KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>>,
    provider_keys: Option<&'r KeyMap<Vec<String>>>,
    runfiles_info: Option<&'r KeyMap<Arc<crate::runfiles::TargetRunfiles>>>,
    declared: Option<&'r Declared>,
    validation: Option<&'r BTreeMap<ConfiguredTargetKey, crate::starlark_types::Depset>>,
    repositories: Option<&'r KeyMap<Arc<BTreeSet<String>>>>,
}

impl ActionPlanning {
    /// Every per-target map, read.
    fn reads(&self) -> MapReads<'_> {
        MapReads {
            dry: Some(&self.dry),
            custom_providers: Some(&self.custom_providers),
            provider_keys: Some(&self.provider_keys),
            runfiles_info: Some(&self.runfiles_info),
            declared: Some(&self.declared),
            validation: Some(&self.validation),
            repositories: Some(&self.repositories),
        }
    }
}

impl PlanReads for ActionPlanning {
    fn dry(&self, key: &ConfiguredTargetKey) -> Option<Artifacts> {
        self.reads().dry(key)
    }

    fn providers(
        &self,
        key: &ConfiguredTargetKey,
    ) -> Option<BTreeMap<String, starlark::values::OwnedFrozenValue>> {
        self.reads().providers(key)
    }

    fn provider(
        &self,
        key: &ConfiguredTargetKey,
        id: &str,
    ) -> Option<starlark::values::OwnedFrozenValue> {
        self.reads().provider(key, id)
    }

    fn provider_keys(&self, key: &ConfiguredTargetKey) -> Option<Vec<String>> {
        self.reads().provider_keys(key)
    }

    fn runfiles_info(
        &self,
        key: &ConfiguredTargetKey,
    ) -> Option<Arc<crate::runfiles::TargetRunfiles>> {
        self.reads().runfiles_info(key)
    }

    fn declared(&self, config: ConfigId, path: &Path) -> Option<Artifact> {
        self.reads().declared(config, path)
    }

    fn validation(&self, key: &ConfiguredTargetKey) -> Option<crate::starlark_types::Depset> {
        self.reads().validation(key)
    }

    fn repositories(&self, key: &ConfiguredTargetKey) -> Option<Arc<BTreeSet<String>>> {
        self.reads().repositories(key)
    }
}

impl PlanReads for MapReads<'_> {
    fn dry(&self, key: &ConfiguredTargetKey) -> Option<Artifacts> {
        self.dry?.get(key).cloned()
    }

    fn providers(
        &self,
        key: &ConfiguredTargetKey,
    ) -> Option<BTreeMap<String, starlark::values::OwnedFrozenValue>> {
        self.custom_providers?.get(key).cloned()
    }

    fn provider(
        &self,
        key: &ConfiguredTargetKey,
        id: &str,
    ) -> Option<starlark::values::OwnedFrozenValue> {
        self.custom_providers?.get(key)?.get(id).cloned()
    }

    fn provider_keys(&self, key: &ConfiguredTargetKey) -> Option<Vec<String>> {
        self.provider_keys?.get(key).cloned()
    }

    fn runfiles_info(
        &self,
        key: &ConfiguredTargetKey,
    ) -> Option<Arc<crate::runfiles::TargetRunfiles>> {
        self.runfiles_info?.get(key).cloned()
    }

    fn declared(&self, config: ConfigId, path: &Path) -> Option<Artifact> {
        self.declared?.get(config, path).cloned()
    }

    fn validation(&self, key: &ConfiguredTargetKey) -> Option<crate::starlark_types::Depset> {
        self.validation?.get(key).cloned()
    }

    fn repositories(&self, key: &ConfiguredTargetKey) -> Option<Arc<BTreeSet<String>>> {
        self.repositories?.get(key).cloned()
    }
}

/// BAZEL_RS_VERIFY_VIEWS: the memoized view of `key` equals the view this
/// edge rebuilt (what the per-edge code computed before W1a): its files,
/// kind, providers (ids and values), rule class, executable and the shared
/// Target identity (pointer). A provider value is one instance per
/// configured target (the committed providers, the native OutputGroupInfo
/// memo), so the rebuilt view holds the very same value (pointer); the
/// framework providers a view build synthesizes afresh — an output file's
/// `_validation` OutputGroupInfo, a coverage configuration's
/// InstrumentedFilesInfo — compare by repr. Rebuilding re-registers the
/// view's artifacts, which checks that their index entries are unchanged
/// ([`register_artifact`] under BAZEL_RS_VERIFY_ARTIFACTS or in debug
/// builds).
fn verify_view(
    key: &ConfiguredTargetKey,
    memoized: &DependencyTarget,
    rebuilt: Result<DependencyTarget, String>,
) {
    let stale = |what: &str, memoized: &dyn std::fmt::Debug, rebuilt: &dyn std::fmt::Debug| {
        stale_view(key, what, memoized, rebuilt)
    };
    let rebuilt = match rebuilt {
        Ok(rebuilt) => rebuilt,
        Err(error) => stale_view(key, "the outcome", &"Ok", &error),
    };
    let (memo, now) = (&**memoized, &*rebuilt);
    if memo.label != now.label {
        stale("label", &memo.label, &now.label);
    }
    if memo.files != now.files {
        stale("files", &memo.files, &now.files);
    }
    let kinds = |view: &analysis::DependencyView| {
        (
            view.is_source,
            view.is_rule,
            view.is_package_group,
            view.is_filegroup,
        )
    };
    if kinds(memo) != kinds(now) {
        stale("target kind", &kinds(memo), &kinds(now));
    }
    let provider_ids =
        |view: &analysis::DependencyView| view.providers.keys().cloned().collect::<Vec<_>>();
    if provider_ids(memo) != provider_ids(now) {
        stale("providers", &provider_ids(memo), &provider_ids(now));
    }
    for (id, value) in &memo.providers {
        let (value, other) = (value.value(), now.providers[id].value());
        let synthesized = matches!(
            id.as_str(),
            crate::output_group_info::PROVIDER_ID | crate::instrumented_files::PROVIDER_ID
        );
        if !value.ptr_eq(other) && (!synthesized || value.to_repr() != other.to_repr()) {
            stale(
                &format!("provider {id}"),
                &value.to_repr(),
                &other.to_repr(),
            );
        }
    }
    if memo.provider_keys != now.provider_keys {
        stale("provider keys", &memo.provider_keys, &now.provider_keys);
    }
    if memo.rule_class != now.rule_class {
        stale("rule class", &memo.rule_class, &now.rule_class);
    }
    if !Arc::ptr_eq(&memo.identity, &now.identity) {
        stale(
            "Target identity",
            &Arc::as_ptr(&memo.identity),
            &Arc::as_ptr(&now.identity),
        );
    }
    let runfiles = |view: &analysis::DependencyView| {
        (
            view.runfiles.files(),
            view.runfiles
                .files_to_run
                .as_ref()
                .map(|files_to_run| files_to_run.executable().cloned()),
        )
    };
    if runfiles(memo) != runfiles(now) {
        stale("runfiles", &runfiles(memo), &runfiles(now));
    }
}

/// The BAZEL_RS_VERIFY_VIEWS failure: a memoized dependency view differs
/// from the one its edge rebuilt.
fn stale_view(
    key: &ConfiguredTargetKey,
    what: &str,
    memoized: &dyn std::fmt::Debug,
    rebuilt: &dyn std::fmt::Debug,
) -> ! {
    panic!(
        "BAZEL_RS_VERIFY_VIEWS: the memoized dependency view of {} in {} is stale: {what} differs\n  memoized: {memoized:?}\n  rebuilt:  {rebuilt:?}",
        key.label, key.config
    )
}

/// Whether two artifacts are the same in every field.
fn same_artifact(a: &Artifact, b: &Artifact) -> bool {
    a.real == b.real
        && a.exec == b.exec
        && a.producer == b.producer
        && a.owner == b.owner
        && a.directory == b.directory
        && a.constant_metadata == b.constant_metadata
        && a.file == b.file
}

/// Whether two artifacts are the same but for their producer: one generated
/// File's artifact as two sharers of the output each name it (their own
/// action) before the merges decide the winner.
fn same_but_producer(a: &Artifact, b: &Artifact) -> bool {
    a.producer.is_some()
        && b.producer.is_some()
        && a.real == b.real
        && a.exec == b.exec
        && a.owner == b.owner
        && a.directory == b.directory
        && a.constant_metadata == b.constant_metadata
        && a.file == b.file
}

/// Whether BAZEL_RS_VERIFY_VIEWS=1 asks to rebuild every memoized
/// dependency view on each later edge and compare (W1a's debug verifier).
fn verify_views() -> bool {
    static VERIFY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("BAZEL_RS_VERIFY_VIEWS").is_some_and(|value| value == "1")
    });
    *VERIFY
}

/// Whether BAZEL_RS_VERIFY_ARTIFACTS=1 asks to check the artifact-index
/// invariant in release builds too (debug builds always check it): a File
/// re-registered with a different Artifact is an internal error
/// ([`register_artifact`]). (W1b's migration verifier also checked, after
/// each commit, that every File the pre-W1b provider-file walk reached from
/// the committed target was registered; it soaked on the whole test suite
/// and on ~/code, and W1d deleted it with the walk. It exempted the
/// status files, now registered for every lookup that can reach one
/// (before it, or by it: [`Engine::indexed_artifact`]).)
fn verify_artifacts() -> bool {
    static VERIFY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("BAZEL_RS_VERIFY_ARTIFACTS").is_some_and(|value| value == "1")
    });
    *VERIFY
}

/// The build's File -> Artifact resolver shared with the analysis workers
/// (S1, docs/PARALLEL_ANALYSIS.md "S1"): looked up per input, never
/// iterated, hashed by the File's path ([`file_hash`], once per lookup or
/// registration: a commit delta carries it) and sharded so that workers
/// building a target's commit delta read it while the coordinator
/// registers. Every entry carries the plan index from which it is visible
/// (its stamp); a reader names its own plan index on every lookup
/// ([`Self::get`]): a registration stamped later — made by a target ahead
/// of its turn — is invisible to it, as it would not exist yet
/// sequentially. There is no global turn: only the coordinator's cursor
/// ([`ArtifactIndex`]) has one.
///
/// T2 (docs/EVALUATOR.md §8, B1): a phase-2 result published before its
/// merge ([`Self::publish_provisional`]) registers its outputs'
/// **provisional** artifacts (producer: its own action), which its
/// dependents' phase 2s read ahead of the merge; the merge's registration
/// replaces them with the canonical ones (a shared output's loser names the
/// winner), and every read of a provisional entry is recorded by the
/// reading delta ([`delta::ProvisionalRead`]) and checked at its own merge.
struct ConcurrentArtifactIndex {
    shards: Box<[std::sync::RwLock<IndexShard>]>,
}

/// One entry of [`ConcurrentArtifactIndex`]: a File, its artifact and the
/// plan index from which it is visible, with the File's hash
/// ([`file_hash`], kept so a growing shard never hashes it again).
struct IndexEntry {
    hash: u64,
    file: File,
    artifact: Artifact,
    stamp: u32,
    /// T2: registered from a published phase-2 result, not merged yet.
    provisional: bool,
    /// T2: the stale artifacts of the File, each a shared output's loser's
    /// own: the provisional artifact a merge replaced with a different one,
    /// or one a later sharer published while the merged entry was already
    /// there (a copy of it registered again — a dependency view memo built
    /// from the published result — is not the invariant's violation).
    superseded: Option<Box<[Artifact]>>,
}

impl IndexEntry {
    /// Whether `artifact` is one of the File's stale artifacts.
    fn is_superseded(&self, artifact: &Artifact) -> bool {
        self.superseded
            .as_deref()
            .is_some_and(|stale| stale.iter().any(|stale| same_artifact(stale, artifact)))
    }

    /// Keep `artifact` as one of the File's stale artifacts.
    fn supersede(&mut self, artifact: Artifact) {
        if !self.is_superseded(&artifact) {
            let mut stale = self.superseded.take().map(Vec::from).unwrap_or_default();
            stale.push(artifact);
            self.superseded = Some(stale.into_boxed_slice());
        }
    }
}

/// One shard of [`ConcurrentArtifactIndex`]: File -> (artifact, stamp),
/// hashed by [`file_hash`] (computed once per lookup or registration).
type IndexShard = hashbrown::HashTable<IndexEntry>;

/// The shards of [`ConcurrentArtifactIndex`] (a power of two).
const ARTIFACT_SHARDS: usize = 64;

/// The hash of a File in [`ConcurrentArtifactIndex`]: FxHash of its path
/// (equal Files have equal paths; Files that share a path — rare — only
/// share a bucket chain).
fn file_hash(file: &File) -> u64 {
    use std::hash::BuildHasher;
    crate::fast_hash::FxBuildHasher::default().hash_one(file.path.as_bytes())
}

/// A value given by reference (cloned when it is kept) or owned (moved).
trait IntoOwned<T>: std::borrow::Borrow<T> {
    fn into_owned(self) -> T;
}

impl<T: Clone> IntoOwned<T> for &T {
    fn into_owned(self) -> T {
        self.clone()
    }
}

impl<T> IntoOwned<T> for T {
    fn into_owned(self) -> T {
        self
    }
}

impl Default for ConcurrentArtifactIndex {
    fn default() -> Self {
        Self {
            shards: (0..ARTIFACT_SHARDS).map(|_| Default::default()).collect(),
        }
    }
}

impl ConcurrentArtifactIndex {
    fn shard(&self, hash: u64) -> &std::sync::RwLock<IndexShard> {
        &self.shards[crate::fast_hash::shard_of(hash, ARTIFACT_SHARDS)]
    }

    /// The registered artifact of `file` visible to the reader at plan
    /// index `reader` (`u32::MAX`: everything).
    fn get(&self, file: &File, reader: u32) -> Option<Artifact> {
        self.get_entry(file, reader).map(|(artifact, _)| artifact)
    }

    /// [`Self::get`] with the stamp of a provisional entry (T2: `Some`
    /// when the artifact comes from a published result not merged yet).
    fn get_entry(&self, file: &File, reader: u32) -> Option<(Artifact, Option<u32>)> {
        let hash = file_hash(file);
        let shard = self.shard(hash).read().unwrap_or_else(|e| e.into_inner());
        shard
            .find(hash, |entry| entry.file == *file)
            // Its own provisional registrations are not the reader's (a
            // build of the publishing entry again registers them).
            .filter(|entry| entry.stamp < reader || (entry.stamp == reader && !entry.provisional))
            .map(|entry| {
                (
                    entry.artifact.clone(),
                    entry.provisional.then_some(entry.stamp),
                )
            })
    }

    /// T2: the entry of `file` now, whatever its stamp: its artifact and
    /// whether it is still provisional (the check of a provisional read at
    /// the reader's merge).
    fn current(&self, file: &File) -> Option<(Artifact, bool, u32)> {
        let hash = file_hash(file);
        let shard = self.shard(hash).read().unwrap_or_else(|e| e.into_inner());
        shard
            .find(hash, |entry| entry.file == *file)
            .map(|entry| (entry.artifact.clone(), entry.provisional, entry.stamp))
    }

    /// T3: the entry of the File at `path`, whatever its kind (a delta's
    /// shared output found by its path).
    fn entry_at(&self, path: &str, reader: u32) -> Option<(File, Artifact)> {
        use std::hash::BuildHasher;
        let hash = crate::fast_hash::FxBuildHasher::default().hash_one(path.as_bytes());
        let shard = self.shard(hash).read().unwrap_or_else(|e| e.into_inner());
        shard
            .find(hash, |entry| entry.file.path == path)
            .filter(|entry| entry.stamp < reader)
            .map(|entry| (entry.file.clone(), entry.artifact.clone()))
    }

    /// T2: register `artifact` of `file` (hashed `hash`) provisionally,
    /// visible from `stamp` (the publishing result's plan index), unless
    /// `file` has an entry. An entry without a producer (a source File,
    /// one artifact whoever registers it) registered later — by an entry
    /// prepared ahead — becomes visible from `stamp`, as the publisher's
    /// merge would make it.
    fn publish_provisional(&self, hash: u64, file: &File, artifact: &Artifact, stamp: u32) {
        let mut shard = self.shard(hash).write().unwrap_or_else(|e| e.into_inner());
        match shard.entry(hash, |entry| entry.file == *file, |entry| entry.hash) {
            hashbrown::hash_table::Entry::Vacant(entry) => {
                entry.insert(IndexEntry {
                    hash,
                    file: file.clone(),
                    artifact: artifact.clone(),
                    stamp,
                    provisional: true,
                    superseded: None,
                });
            }
            hashbrown::hash_table::Entry::Occupied(mut entry) => {
                let entry = entry.get_mut();
                if entry.stamp > stamp
                    && entry.artifact.producer.is_none()
                    && artifact.producer.is_none()
                {
                    check_reregistered(&entry.file, &entry.artifact, artifact);
                    entry.stamp = stamp;
                } else if entry.stamp < stamp
                    && artifact.producer.is_some()
                    && !same_artifact(&entry.artifact, artifact)
                {
                    // A later sharer (in plan order) of a File an earlier
                    // entry registered (merged, or published ahead of its
                    // merge) publishes its own action as producer: it is
                    // the shared output's loser (the merges name the
                    // earlier entry's), and the copies of its artifact its
                    // readers' prepares register are stale, not a second
                    // artifact. The entry itself is left as it is.
                    entry.supersede(artifact.clone());
                }
            }
        }
    }

    /// [`register_artifact`]'s lookup and registration under one hash and
    /// one lock (`hash`: the [`file_hash`] of `file`): an entry of `file`
    /// visible to `reader` is kept (checked
    /// against `artifact`, [`check_reregistered`]); otherwise `artifact` is
    /// registered, visible from `stamp` (replacing a registration made
    /// ahead of its turn, which becomes visible from the earlier stamp).
    ///
    /// T2: a merge's registration (`provisional` false) replaces a
    /// provisional entry (keeping a different one as `superseded`); a
    /// prepare's on a worker (`provisional`: its dependency views read
    /// published results) keeps a provisional entry as it is (a new one is
    /// a source File's: no producer to choose).
    fn register(
        &self,
        hash: u64,
        file: impl IntoOwned<File>,
        artifact: impl IntoOwned<Artifact>,
        reader: u32,
        stamp: u32,
        provisional: bool,
    ) {
        self.register_visible(hash, file, artifact, reader, stamp, provisional);
    }

    /// [`Self::register`]; whether `file`'s entry was canonical and visible
    /// to `reader` already (a worker prepare's: it stays so, canonical
    /// entries are never withdrawn and their stamps only lower).
    fn register_visible(
        &self,
        hash: u64,
        file: impl IntoOwned<File>,
        artifact: impl IntoOwned<Artifact>,
        reader: u32,
        stamp: u32,
        provisional: bool,
    ) -> bool {
        // An entry visible to `reader` already, canonical: kept as it is
        // (the write path below does only the check) — under the read lock
        // (a dependency view's hit registers each of its artifacts again on
        // every edge: the write lock showed on the walk workers; a merge's
        // registrations are mostly new, locked once).
        if provisional {
            let shard = self.shard(hash).read().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = shard.find(hash, |entry| entry.file == *file.borrow())
                && !entry.provisional
                && entry.stamp <= reader
            {
                if !entry.is_superseded(artifact.borrow()) {
                    check_reregistered(&entry.file, &entry.artifact, artifact.borrow());
                }
                return true;
            }
        }
        let mut shard = self.shard(hash).write().unwrap_or_else(|e| e.into_inner());
        match shard.entry(
            hash,
            |entry| entry.file == *file.borrow(),
            |entry| entry.hash,
        ) {
            hashbrown::hash_table::Entry::Occupied(mut entry) => {
                let entry = entry.get_mut();
                if entry.provisional {
                    // Only a merge's registration makes it canonical.
                    if !provisional {
                        if !same_artifact(&entry.artifact, artifact.borrow()) {
                            let stale =
                                std::mem::replace(&mut entry.artifact, artifact.into_owned());
                            entry.supersede(stale);
                        }
                        entry.provisional = false;
                        entry.stamp = entry.stamp.min(stamp);
                    } else if entry.stamp > reader && artifact.borrow().producer.is_none() {
                        // A later entry's published registration of a File
                        // this earlier prepare's view hands over (a source
                        // File's: one artifact whoever registers it). A
                        // generated File's producer is chosen by the merges
                        // only: left as it is.
                        entry.artifact = artifact.into_owned();
                        entry.stamp = stamp;
                        entry.provisional = false;
                    }
                } else if entry.stamp <= reader {
                    if !entry.is_superseded(artifact.borrow()) {
                        check_reregistered(&entry.file, &entry.artifact, artifact.borrow());
                    }
                } else if provisional && artifact.borrow().producer.is_some() {
                    // A worker prepare's view copy of a generated File a
                    // later entry's merge registered: never replaces it (it
                    // may be a stale copy naming a shared output's loser);
                    // the same artifact becomes visible from here.
                    if same_artifact(&entry.artifact, artifact.borrow()) {
                        entry.stamp = entry.stamp.min(stamp);
                    }
                } else {
                    entry.artifact = artifact.into_owned();
                    entry.stamp = entry.stamp.min(stamp);
                }
            }
            hashbrown::hash_table::Entry::Vacant(_)
                if provisional && artifact.borrow().producer.is_some() =>
            {
                // A worker prepare never makes a generated File's producer:
                // its dependencies' results registered their outputs
                // (provisionally, if published). Left unregistered: a read
                // of it is recorded as missing and checked at the merge.
                if cfg!(debug_assertions) || verify_artifacts() {
                    panic!(
                        "internal error: a prepare ahead of its merge registered generated File {} that no published result registered",
                        file.borrow().path
                    );
                }
            }
            hashbrown::hash_table::Entry::Vacant(entry) => {
                entry.insert(IndexEntry {
                    hash,
                    file: file.into_owned(),
                    artifact: artifact.into_owned(),
                    stamp,
                    provisional: false,
                    superseded: None,
                });
            }
        }
        false
    }

    /// T2: an entry still provisional (its publisher never merged it), by
    /// path and stamp: none once a walk merged every entry it published.
    /// The first provisional entry published by a plan entry before
    /// `limit` (task D: early jobs of later entries publish theirs ahead of
    /// their walk).
    fn first_provisional(&self, limit: u32) -> Option<(String, u32)> {
        self.shards.iter().find_map(|shard| {
            shard
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|entry| entry.provisional && entry.stamp < limit)
                .map(|entry| (entry.file.path.to_string(), entry.stamp))
        })
    }

    /// `--keep_going`: the provisional entries published by plan entry
    /// `stamp`, which failed or was skipped at its turn, are withdrawn (the
    /// walk never registers a failed target's outputs; a later entry
    /// sharing such a path registers it as its own). Their readers are
    /// dependents of the entry (skipped too) or check their reads at their
    /// merge (a read of an entry gone differs).
    fn withdraw(&self, stamp: u32) {
        for shard in self.shards.iter() {
            shard
                .write()
                .unwrap_or_else(|e| e.into_inner())
                // (A producer-less source File's entry whose stamp a
                // publication lowered to `stamp` is a later entry's too:
                // kept.)
                .retain(|entry| {
                    !(entry.provisional
                        && entry.stamp == stamp
                        && entry.artifact.producer.is_some())
                });
        }
    }

    fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.read().unwrap_or_else(|e| e.into_inner()).len())
            .sum()
    }

    /// The footprint report's walk over every entry.
    fn for_each_shard(&self, mut each: impl FnMut(&IndexShard)) {
        for shard in self.shards.iter() {
            each(&shard.read().unwrap_or_else(|e| e.into_inner()));
        }
    }
}

/// A cheap 64-bit key of a File for filtering (equal Files have equal
/// keys): its path's length and last 16 bytes, mixed.
fn quick_key(file: &File) -> u64 {
    let path = file.path.as_bytes();
    let mut tail = [0u8; 16];
    let start = path.len().saturating_sub(16);
    tail[..path.len() - start].copy_from_slice(&path[start..]);
    let low = u64::from_le_bytes(tail[..8].try_into().unwrap_or_default());
    let high = u64::from_le_bytes(tail[8..].try_into().unwrap_or_default());
    let mixed = (low ^ high.rotate_left(29) ^ (path.len() as u64).rotate_left(47))
        .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    mixed ^ (mixed >> 31)
}

/// The coordinator's cursor over the build's [`ConcurrentArtifactIndex`]
/// (ActionPlanning::artifact_index): the plan index it reads at and the
/// stamp of what it registers. Workers read the shared index with their
/// own plan index instead.
struct ArtifactIndex {
    shared: Arc<ConcurrentArtifactIndex>,
    /// The plan index of the target at its turn while phase 2 walks the
    /// plan (P3): a registration stamped later is not visible yet.
    /// `u32::MAX` (everything visible) outside a walk.
    turn: u32,
    /// The stamp of new registrations: the turn, or the plan index of the
    /// target prepared or committed ahead (Self::stamp_ahead).
    stamp: u32,
    /// T2: its registrations are provisional (a prepare on a worker reading
    /// published results, [`prepare::SharedPrepare::frozen`]).
    provisional: bool,
}

impl Default for ArtifactIndex {
    fn default() -> Self {
        Self {
            shared: Default::default(),
            turn: u32::MAX,
            stamp: 0,
            provisional: false,
        }
    }
}

impl ArtifactIndex {
    /// The registered artifact of `file` visible at this point.
    fn get(&self, file: &File) -> Option<Artifact> {
        self.shared.get(file, self.turn)
    }

    /// [`ConcurrentArtifactIndex::register`] at this point: an entry
    /// visible now is kept, else `artifact` is registered (replacing a
    /// registration made ahead of its turn, which becomes visible from now
    /// on).
    fn register(&self, hash: u64, file: impl IntoOwned<File>, artifact: impl IntoOwned<Artifact>) {
        self.shared.register(
            hash,
            file,
            artifact,
            self.turn,
            self.stamp,
            self.provisional,
        );
    }

    /// [`register_artifact`] of a worker prepare's view: whether `file`'s
    /// entry was canonical and visible at this turn already
    /// ([`ConcurrentArtifactIndex::register_visible`]).
    fn register_visible(&self, file: &File, artifact: &Artifact) -> bool {
        self.shared.register_visible(
            file_hash(file),
            file,
            artifact,
            self.turn,
            self.stamp,
            self.provisional,
        )
    }

    fn len(&self) -> usize {
        self.shared.len()
    }

    /// Phase 2 walks the plan with targets prepared ahead (stamps matter).
    fn walking(&self) -> bool {
        self.turn != u32::MAX
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[cfg(test)]
    fn contains_key(&self, file: &File) -> bool {
        self.get(file).is_some()
    }

    /// Phase 2 walks the plan: the target at index `turn` is at its turn.
    fn at_turn(&mut self, turn: usize) {
        let turn = u32::try_from(turn).unwrap_or(u32::MAX - 1);
        self.turn = turn;
        self.stamp = turn;
    }

    /// The target at `index` is prepared ahead of its turn: it sees what
    /// would be registered at its turn (stamps up to `index`), and what it
    /// registers becomes visible at its turn. Returns what to restore.
    fn stamp_ahead(&mut self, index: usize) -> (u32, u32) {
        let index = u32::try_from(index).unwrap_or(u32::MAX - 1);
        (
            std::mem::replace(&mut self.turn, index),
            std::mem::replace(&mut self.stamp, index),
        )
    }

    fn restore_stamp(&mut self, (turn, stamp): (u32, u32)) {
        self.turn = turn;
        self.stamp = stamp;
    }

    /// The walk ended: everything is visible.
    fn walk_done(&mut self) {
        self.turn = u32::MAX;
        self.stamp = 0;
    }
}

/// Register `artifact` as the Artifact of `file` in the build's one
/// resolver (W1b registration invariant, PLAN-L1 §2.1). A File is
/// registered once: a second registration keeps the first entry, which the
/// invariant makes the same Artifact — re-registering it with a different
/// one is an internal error, checked in debug builds and under
/// BAZEL_RS_VERIFY_ARTIFACTS.
fn register_artifact(index: &ArtifactIndex, file: &File, artifact: &Artifact) {
    index.register(file_hash(file), file, artifact);
}

/// [`register_artifact`] of an owned File hashed as `hash` ([`file_hash`])
/// and Artifact (the merge of a commit delta): nothing is hashed or cloned
/// to register them.
fn register_owned_artifact(index: &ArtifactIndex, hash: u64, file: File, artifact: Artifact) {
    debug_assert_eq!(hash, file_hash(&file), "internal error: a stale File hash");
    index.register(hash, file, artifact);
}

/// [`register_artifact`]'s invariant: a File registered again is
/// registered with the same Artifact (checked in debug builds and under
/// BAZEL_RS_VERIFY_ARTIFACTS).
fn check_reregistered(file: &File, registered: &Artifact, artifact: &Artifact) {
    if (cfg!(debug_assertions) || verify_artifacts()) && !same_artifact(registered, artifact) {
        panic!(
            "internal error: File {} re-registered with a different artifact: registered {registered:?}, now {artifact:?}",
            file.path
        );
    }
}

/// The File/Artifact identity of a committed output (review F2 of
/// d2fd11c): the File a rule declared — what its own Starlark code holds,
/// returns in providers and registers as an action output — is the File its
/// Artifact computes, which dependency views hand to consumers, so one
/// artifact never reaches a consumer as two Files. Both follow one
/// short-path rule (crate::label::generated_short_path). The workspace
/// status files are held to it too: ctx.info_file / ctx.version_file are
/// their artifacts' Files, planned or bare ([`Artifact::workspace_status`],
/// checked where [`Engine::ensure_workspace_status`] registers them). A
/// divergence is an internal error, checked in debug builds and under
/// BAZEL_RS_VERIFY_ARTIFACTS like [`register_artifact`].
fn verify_declared_file(file: &File, artifact: &Artifact) {
    if (cfg!(debug_assertions) || verify_artifacts()) && artifact.file != *file {
        panic!(
            "internal error: declared output {} differs from its artifact's File: declared {file:?}, artifact {:?}",
            file.path, artifact.file
        );
    }
}

/// Configured target keys by index (MEM4): the planned request's hidden
/// top-level artifacts name their target by index, one key per target.
#[derive(Default)]
struct KeyTable {
    keys: Vec<ConfiguredTargetKey>,
    index: HashMap<ConfiguredTargetKey, usize>,
}

impl KeyTable {
    /// The index of `key`, added on first use.
    fn index(&mut self, key: ConfiguredTargetKey) -> usize {
        if let Some(index) = self.index.get(&key) {
            return *index;
        }
        let index = self.keys.len();
        self.keys.push(key.clone());
        self.index.insert(key, index);
        index
    }
}

/// The mutable planning fields an aspect application needs (N58): the same
/// maps [`Engine::plan_dependency_view`] takes individually, grouped so the
/// aspect planner can recurse (an aspect application plans its own
/// dependencies through the shared machinery).
struct PlanState<'a> {
    pub dry: &'a mut DryMap,
    pub custom_providers: &'a mut KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>,
    pub provider_keys: &'a mut KeyMap<Vec<String>>,
    pub runfiles_info: &'a mut KeyMap<Arc<crate::runfiles::TargetRunfiles>>,
    pub artifact_index: &'a mut ArtifactIndex,
    pub declared: &'a mut Declared,
    pub native_output_groups:
        &'a mut BTreeMap<ConfiguredTargetKey, starlark::values::OwnedFrozenValue>,
    pub validation: &'a mut BTreeMap<ConfiguredTargetKey, crate::starlark_types::Depset>,
    pub target_identities: &'a mut TargetIdentities,
    pub aspect_providers: &'a mut BTreeMap<
        crate::aspects::AspectApplicationKey,
        BTreeMap<String, starlark::values::OwnedFrozenValue>,
    >,
    pub aspect_target_identities: &'a mut AspectTargetIdentities,
    pub nodes: &'a mut lowering::PlannedNodes,
    pub producers: &'a mut Producers,
    pub source_inputs: &'a mut BTreeMap<String, SourceInputs>,
    pub client_environment: &'a ClientEnvironment,
    pub status_client_environment: &'a ClientEnvironment,
    pub workspace_status: &'a mut Option<WorkspaceStatusPlan>,
    pub views: &'a mut DependencyViews,
    pub input_groups: &'a delta::InputGroups,
    pub input_memos: &'a delta::InputMemos,
    pub listed_tree_actions: &'a mut usize,
    /// The planned targets' transitive repositories (an aspect
    /// application's, B62: crate::aspect_repositories).
    pub repositories: &'a KeyMap<Arc<BTreeSet<String>>>,
}

impl ActionPlanning {
    /// Size the per-target maps phase 2 fills for `plan` up front (no
    /// rehashing while it merges): a files-to-build entry per planned
    /// target, providers and runfiles per Starlark rule target — about
    /// what they hold at the end (natives add runfiles; aspects and
    /// top-level additions add entries), so no larger than growth makes
    /// them.
    fn presize(&mut self, plan: &Plan) {
        let starlark = plan
            .iter()
            .filter(|(_, rule)| rule.custom.is_some())
            .count();
        self.dry.reserve(plan.len().saturating_sub(self.dry.len()));
        self.custom_providers
            .reserve(starlark.saturating_sub(self.custom_providers.len()));
        self.provider_keys
            .reserve(starlark.saturating_sub(self.provider_keys.len()));
        self.runfiles_info
            .reserve(starlark.saturating_sub(self.runfiles_info.len()));
    }

    /// Reborrow every planning field (the caller's bindings stay usable).
    fn plan_state(&mut self) -> PlanState<'_> {
        let ActionPlanning {
            dry,
            custom_providers,
            provider_keys,
            runfiles_info,
            artifact_index,
            declared,
            producers,
            nodes,
            source_inputs,
            client_environment,
            status_client_environment,
            native_output_groups,
            validation,
            aspect_providers,
            target_identities,
            aspect_target_identities,
            workspace_status,
            views,
            input_groups,
            input_memos,
            listed_tree_actions,
            repositories,
            ..
        } = self;
        PlanState {
            dry,
            custom_providers,
            provider_keys,
            runfiles_info,
            artifact_index,
            declared,
            native_output_groups,
            validation,
            target_identities,
            aspect_providers,
            aspect_target_identities,
            nodes,
            producers,
            source_inputs,
            client_environment,
            status_client_environment,
            workspace_status,
            views,
            input_groups,
            input_memos,
            listed_tree_actions,
            repositories,
        }
    }
}

/// The per-build workspace status plan (N63): the computed status and the
/// system write node's artifacts (the one BazelWorkspaceStatusAction's
/// stable and volatile outputs — Bazel has ONE action with both outputs,
/// BazelWorkspaceStatusModule.java:87-98).
struct WorkspaceStatusPlan {
    computed: crate::workspace_status::ComputedWorkspaceStatus,
    stable: Artifact,
    volatile: Artifact,
}
/// What `bazel run` executes after the build (Engine::build_for_run).
#[derive(Clone, Debug)]
struct RunPlan {
    /// FilesToRunProvider.getExecutable, `None` when not executable.
    executable: Option<Artifact>,
    /// The runfiles tree's MANIFEST (RunfilesSupport), if any.
    tree: Option<Artifact>,
    /// The runfiles mapping of the RunfilesSupport (RunfilesNodes::entries).
    entries: Option<Vec<(Arc<str>, Option<Artifact>)>>,
    settings: crate::runfiles::RunSettings,
    /// The configuration of the target (its output directory mnemonic).
    config: ConfigId,
    /// The producers of the target's top-level artifacts
    /// (crate::request::PlannedRun::completion).
    completion: Vec<String>,
    /// A test's coverage additions with their inputs' artifacts.
    coverage: Option<PlannedTestCoverage>,
    /// The top-level targets' baseline coverage files (the first coverage
    /// test carries them, crate::request::PlannedCoverage::baselines).
    baselines: Vec<(String, Artifact)>,
}

/// What a later request of a subset of a build's targets reuses
/// (crate::snapshot::derive), per requested label: the producers of what
/// building it builds (its requested and hidden top-level artifacts, as a
/// target that is not run), and of what running it as a test builds, with
/// its run plan (planned for a `test` run, or on the side for a test rule
/// that was only built). The workspace status nodes are left out.
#[derive(Default)]
struct DeriveRoots {
    build: BTreeMap<Label, BTreeSet<String>>,
    run: BTreeMap<Label, BTreeSet<String>>,
    /// Run plans of test rules this build did not run (`trees` false).
    side: BTreeMap<Label, RunPlan>,
}

/// A test's coverage additions and its coverage inputs' artifacts by exec path.
type PlannedTestCoverage = (Arc<crate::runfiles::TestCoverage>, Vec<(String, Artifact)>);

/// RunCommand.isExecutable (runtime/commands/RunCommand.java:1186-1211):
/// whether a target may be run before it is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runnable {
    /// A file, an executable rule or an alias (AliasProvider.mayBeAlias).
    Yes,
    /// A test rule (TargetUtils.isTestRule).
    Test,
    No,
}

/// The executable of a `run` build (crate::engine::Engine::build_for_run).
#[derive(Clone, Debug)]
pub struct RunTarget {
    /// The published executable (FilesToRunProvider.getExecutable).
    pub executable: PathBuf,
    /// The native runfiles root holding `bazel-out/...`: the published
    /// executable sibling and its `.runfiles` tree (the execroot of
    /// RunfilesSupport.getRunfilesDirectory), when the target has runfiles
    /// support.
    pub runfiles: Option<RunRunfiles>,
    pub settings: crate::runfiles::RunSettings,
    /// The executable's exec path (`bazel-out/<cfg>/bin/<pkg>/<name>`).
    pub executable_exec: PathBuf,
    /// The executable's runfiles path relative to the workspace runfiles
    /// directory (Artifact.getRunfilesPath: `pkg/name`, `../repo/pkg/name`).
    pub executable_short_path: String,
    /// The runfiles mapping with published paths (`None`: an empty file),
    /// when the target has runfiles support.
    pub entries: Option<Vec<(String, Option<PathBuf>)>>,
    /// The runfiles paths of `entries` that are unresolved symlink
    /// artifacts (their published path is the symlink itself, staged with
    /// its link text like SymlinkTreeHelper.createRunfilesSymlinks).
    pub symlinks: BTreeSet<String>,
    /// The output directory mnemonic of the target's configuration.
    pub mnemonic: String,
    /// The configuration's action environment (N42), TestPolicy step 2.
    pub action_env: crate::action_env::ActionEnvironment,
    /// The configuration's `--test_env` environment (N42), TestPolicy step 3.
    pub test_env: crate::action_env::ActionEnvironment,
    /// A coverage test action's additions (docs/COVERAGE.md).
    pub coverage: Option<crate::request::RunCoverage>,
}

/// What one request plans ([`Engine::plan_request`]).
pub struct RequestSpec<'a> {
    /// The command and what only it reads after planning (the tests of
    /// `test`, the test properties of a `run` target).
    pub command: crate::request::RequestCommand,
    /// The targets to build.
    pub build: &'a [Label],
    /// The run/test targets whose executables and runfiles are planned too
    /// (crate::request::PlannedRun).
    pub runs: &'a [Label],
    /// Whether the run targets need their runfiles tree (`run`,
    /// RunCommand.ensureRunfilesBuilt), or only the runfiles artifacts
    /// (`test` stages them itself).
    pub trees: bool,
}

impl<'a> RequestSpec<'a> {
    /// `bazel build LABELS`.
    pub fn build(labels: &'a [Label]) -> Self {
        Self {
            command: crate::request::RequestCommand::Build,
            build: labels,
            runs: &[],
            trees: true,
        }
    }
}

/// The runfiles of a `run` target.
#[derive(Clone, Debug)]
pub struct RunRunfiles {
    /// `<root>/bazel-out/<cfg>/bin/<pkg>/<name>.runfiles`.
    pub directory: PathBuf,
    /// `<root>/bazel-out/<cfg>/bin/<pkg>/<name>`, a hardlink of the executable blob.
    pub executable: PathBuf,
    /// `<root>`, the analog of Bazel's execution root for BUILD_EXECROOT.
    pub root: PathBuf,
}

/// The native actions of one RunfilesSupport (analysis/RunfilesSupport.java:280-347).
#[derive(Clone, Debug)]
struct RunfilesNodes {
    /// SymlinkTreeAction's `<exe>.runfiles/MANIFEST`: built with the target
    /// under --build_runfile_links, by `run` otherwise (absent without
    /// runfiles manifests).
    tree: Option<Artifact>,
    /// SourceManifestAction's `<exe>.runfiles_manifest`
    /// (--build_runfile_manifests).
    manifest: Option<Artifact>,
    /// RepoMappingManifestAction's `<exe>.repo_mapping`.
    repo_mapping: Artifact,
    /// The executable.
    executable: Artifact,
    /// The runfiles mapping (Runfiles.getRunfilesInputs, `_repo_mapping`
    /// included): each runfiles path with its artifact, `None` for an empty
    /// file. A test action stages these by content (N23g).
    entries: Vec<(Arc<str>, Option<Artifact>)>,
    /// Prefix conflicts reported by the manifest action, with the rule's
    /// location and the conflict policy (ERROR when true).
    conflicts: Vec<String>,
    conflict_error: bool,
    location: Option<String>,
}

/// The targets whose `Target.actions` views the analysis keeps
/// ([`Engine::inspected_targets`]): the named labels (in every
/// configuration), or every target when a requested analysis test's
/// attribute aspect propagates.
#[derive(Clone, Debug, Default)]
pub(crate) struct InspectedTargets {
    labels: HashSet<Label>,
    every: bool,
}

impl InspectedTargets {
    pub(crate) fn contains(&self, label: &Label) -> bool {
        self.every || self.labels.contains(label)
    }
}

/// An analyzed rule target in its configuration.
#[derive(Clone, Debug, Default)]
struct ConfiguredNode {
    // The rarely set providers are boxed (mem3): most nodes set one field
    // or none, and a node is ~0.1 KB instead of ~0.4.
    /// Actionless configured result, distinct from an analysis failure.
    /// Causes share a DAG and never retain prerequisite provider heaps.
    incompatible: Option<Arc<compatibility::Incompatibility>>,
    /// ConfigMatchingProvider of an analyzed `config_setting` (forwarded by
    /// aliases).
    matching: Option<Box<ConfigMatching>>,
    /// The native BuildSettingProvider (forwarded by `alias`, overridden by
    /// label_flag/label_setting; rules/LateBoundAlias.java:58-79).
    build_setting: Option<Box<BuildSettingInfo>>,
    /// The direct `actual` of `alias`, `label_flag` and `label_setting`
    /// (AliasConfiguredTarget, rules/AliasConfiguredTarget.java:99-123).
    actual: Option<Label>,
    /// ConstraintSettingInfo of a `constraint_setting` (forwarded by aliases).
    constraint_setting: Option<Box<ConstraintSettingInfo>>,
    /// ConstraintValueInfo of a `constraint_value` (forwarded by aliases).
    constraint_value: Option<Box<ConstraintValueInfo>>,
    /// PlatformInfo of a `platform` (forwarded by aliases).
    platform: Option<Arc<PlatformInfo>>,
    /// ToolchainTypeInfo of a `toolchain_type` (forwarded by aliases).
    toolchain_type: Option<Box<ToolchainTypeInfo>>,
    /// DeclaredToolchainInfo of a `toolchain` (forwarded by aliases).
    declared_toolchain: Option<Arc<DeclaredToolchainInfo>>,
    /// ConfigFeatureFlagProvider of a `config_feature_flag` (forwarded by
    /// aliases; Starlark FeatureFlagInfo values are phase-2 providers).
    feature_flag: Option<Box<crate::feature_flags::FeatureFlagValue>>,
    /// The testonly errors of a Starlark rule's edges in a configuration
    /// that allows analysis failures (`in KIND rule L: non-test target ...`):
    /// prerequisite validation errors like Self::starlark_prerequisite_errors'
    /// (B70).
    suppressed_testonly: Vec<String>,
}

impl ConfiguredNode {
    /// The node, shared: a node with nothing set (a rule target with none of
    /// the native providers above, most of them) is one process-wide
    /// allocation instead of one per configured target (mem3: ~0.4 KB each,
    /// 278,000 on rules_py). Nodes are read through the `Arc` only, never
    /// compared by address.
    fn into_shared(self) -> Arc<ConfiguredNode> {
        static EMPTY: std::sync::LazyLock<Arc<ConfiguredNode>> =
            std::sync::LazyLock::new(|| Arc::new(ConfiguredNode::default()));
        let ConfiguredNode {
            incompatible,
            matching,
            build_setting,
            actual,
            constraint_setting,
            constraint_value,
            platform,
            toolchain_type,
            declared_toolchain,
            feature_flag,
            suppressed_testonly,
        } = &self;
        let empty = incompatible.is_none()
            && matching.is_none()
            && build_setting.is_none()
            && actual.is_none()
            && constraint_setting.is_none()
            && constraint_value.is_none()
            && platform.is_none()
            && toolchain_type.is_none()
            && declared_toolchain.is_none()
            && feature_flag.is_none()
            && suppressed_testonly.is_empty();
        if empty {
            Arc::clone(&EMPTY)
        } else {
            Arc::new(self)
        }
    }
}

/// A failure of toolchain resolution: a ToolchainException, reported as
/// `While resolving toolchains for target L (CONFIG): MESSAGE` at the
/// rule's location (skyframe/toolchains/ToolchainException.java:67-91), or
/// an error that already carries its own report (the analysis error of a
/// prerequisite, ConfiguredValueCreationException, which
/// asConfiguredValueCreationException propagates unchanged).
/// A configuration's registered execution platforms, in order
/// (RegisteredExecutionPlatformsValue).
type ExecutionPlatforms = Arc<Vec<Arc<PlatformInfo>>>;

/// What a registration pattern registers (Engine::expand_registration_patterns).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Registration {
    Toolchain,
    ExecutionPlatform,
}

impl Registration {
    fn noun(self) -> &'static str {
        match self {
            Self::Toolchain => "toolchain",
            Self::ExecutionPlatform => "execution platform",
        }
    }
}

/// Attribute.getName of a Starlark rule's attribute: a private `_x` is
/// `$x` natively (StarlarkRuleClassFunctions.java:1855, Attribute.getStarlarkName,
/// packages/Attribute.java:2307-2312), as dependency errors name it
/// (DependencyProducer.getMessageWithEdgeTransitionInfo, :258-266).
fn native_attribute_name(name: &str) -> std::borrow::Cow<'_, str> {
    match name.strip_prefix('_') {
        Some(rest) => format!("${rest}").into(),
        None => name.into(),
    }
}

/// Engine::platform_resolution_error's split as a ResolutionError: a
/// loading error names the label as a non-platform; other errors keep their
/// reported lines and wrap the last one.
fn platform_resolution_failure(label: &Label, error: PlatformError) -> ResolutionError {
    let text = match error {
        PlatformError::Missing { .. } => crate::platforms::not_a_platform(label),
        PlatformError::Other(text) => text,
    };
    match text.rsplit_once('\n') {
        Some((events, last)) => ResolutionError::Reported(events.to_owned(), last.to_owned()),
        None => ResolutionError::Toolchain(text),
    }
}

#[derive(Clone, Debug)]
enum ResolutionError {
    Toolchain(String),
    /// An error that aborts the analysis of the requested target
    /// (`Analysis of target 'L' failed; build aborted: MESSAGE`).
    Aborted(String),
    /// A ToolchainException preceded by reported events (a loading event).
    Reported(String, String),
    Propagated(String),
}

/// Why a platform label could not be resolved (PlatformFunction).
/// A target platform's resolution (`Engine::platforms`).
type PlatformResult = Result<Arc<PlatformInfo>, PlatformError>;

#[derive(Clone, Debug)]
enum PlatformError {
    /// A package or target loading error (NoSuchThingException, propagated
    /// unchanged by InvalidPlatformException, PlatformLookupUtil.java:186-190).
    Missing {
        class: &'static str,
        message: String,
    },
    /// Any other failure, its full text.
    Other(String),
}

impl PlatformError {
    /// A `no such target`/`no such package` loading error, or another error.
    fn loading(error: String) -> Self {
        let class = if error.starts_with("no such target '") {
            "NoSuchTargetException"
        } else if error.starts_with("no such package '") {
            if error.contains("BUILD file not found") {
                "BuildFileNotFoundException"
            } else {
                "NoSuchPackageException"
            }
        } else {
            return Self::Other(error);
        };
        Self::Missing {
            class,
            message: error,
        }
    }

    /// The text of a failing target platform: Bazel 9.3 prints the loading
    /// exception itself (`com.google.devtools.build.lib.packages.CLASS:
    /// MESSAGE`, paired capture A4/platforms_e_nope, U/.../platforms_missing).
    fn target_text(&self) -> String {
        match self {
            Self::Missing { class, message } => {
                format!("com.google.devtools.build.lib.packages.{class}: {message}")
            }
            Self::Other(text) => text.clone(),
        }
    }
}

/// The platform providers of a `constraint_setting`, `constraint_value` or
/// `platform` target.
type PlatformProviders = (
    Option<ConstraintSettingInfo>,
    Option<ConstraintValueInfo>,
    Option<Arc<PlatformInfo>>,
);

/// A native provider an attribute requires (`mandatoryProviders`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeProvider {
    ConstraintSetting,
    ConstraintValue,
    Platform,
    ToolchainType,
}

impl NativeProvider {
    /// BuiltinProvider names (RequiredProviders.getDescription quotes them,
    /// packages/RequiredProviders.java:209-213).
    fn name(self) -> &'static str {
        match self {
            Self::ConstraintSetting => "ConstraintSettingInfo",
            Self::ConstraintValue => "ConstraintValueInfo",
            Self::Platform => "PlatformInfo",
            Self::ToolchainType => "ToolchainTypeInfo",
        }
    }

    fn provided_by(self, node: &ConfiguredNode) -> bool {
        match self {
            Self::ConstraintSetting => node.constraint_setting.is_some(),
            Self::ConstraintValue => node.constraint_value.is_some(),
            Self::Platform => node.platform.is_some(),
            Self::ToolchainType => node.toolchain_type.is_some(),
        }
    }
}

/// A label attribute of a native rule as RuleContext.Builder validates its
/// prerequisites (analysis/RuleContext.java:1845-1880, 2002-2093, 2165-2172):
/// every attribute here allows no files.
struct PrerequisiteAttribute {
    name: &'static str,
    labels: Vec<String>,
    /// `allowedRuleClasses` (empty: any rule).
    allowed_rule_classes: &'static [&'static str],
    mandatory_provider: Option<NativeProvider>,
}

/// Rule.useToolchainResolution (packages/Rule.java:846-854) of the native
/// rule classes and Starlark rules: disabled for `constraint_setting`,
/// `constraint_value`, `platform`, `toolchain`, `toolchain_type`
/// (ToolchainResolutionMode.DISABLED, rules/platform/*Rule.java,
/// rules/ToolchainType.java:62), label settings and Starlark build settings
/// (rules/LabelBuildSettings.java:99, packages/RuleClass.java:916-918),
/// conditional for `alias` (select() keys or target_compatible_with,
/// rules/Alias.java:78-98) and `config_setting` (non-empty constraint_values,
/// rules/config/ConfigRuleClasses.java:196-201), enabled otherwise.
fn uses_toolchain_resolution(rule: &Rule) -> bool {
    if let Some(custom) = &rule.custom {
        return custom.build_setting.is_none();
    }
    match (&rule.kind, &rule.native) {
        (RuleKind::PackageGroup(_), _) => false,
        (RuleKind::Native("alias"), Some(native)) => {
            !configured_attributes::rule_config_dependencies(rule).is_empty()
                || !native.labels("target_compatible_with").is_empty()
                || native.configurable.contains_key("target_compatible_with")
        }
        (RuleKind::Native("config_setting"), Some(native)) => {
            !native.labels("constraint_values").is_empty()
        }
        (
            RuleKind::Native(
                "label_flag"
                | "label_setting"
                | "constraint_setting"
                | "constraint_value"
                | "platform"
                | "toolchain"
                | "toolchain_type"
                | "config_feature_flag",
            ),
            _,
        ) => false,
        _ => true,
    }
}

/// The label attributes of `constraint_setting` (ConstraintSettingRule.java:84-89),
/// `constraint_value` (ConstraintValueRule.java:56-63) and `platform`
/// (PlatformRule.java:75-89, 149-152), in rule-class attribute order.
fn platform_prerequisite_attributes(rule: &Rule) -> Vec<PrerequisiteAttribute> {
    let Some(native) = &rule.native else {
        return Vec::new();
    };
    let label = |name: &str| match native.attrs.get(name) {
        Some(crate::custom_rule::AttrValue::Label(Some(text))) => vec![text.clone()],
        _ => Vec::new(),
    };
    match rule.kind {
        RuleKind::Native("constraint_setting") => vec![PrerequisiteAttribute {
            name: "refines_constraint_value",
            labels: label("refines_constraint_value"),
            allowed_rule_classes: &["constraint_value"],
            mandatory_provider: Some(NativeProvider::ConstraintValue),
        }],
        RuleKind::Native("constraint_value") => vec![PrerequisiteAttribute {
            name: "constraint_setting",
            labels: label("constraint_setting"),
            allowed_rule_classes: &["constraint_setting"],
            mandatory_provider: Some(NativeProvider::ConstraintSetting),
        }],
        RuleKind::Native("platform") => vec![
            PrerequisiteAttribute {
                name: "constraint_values",
                labels: native.labels("constraint_values"),
                allowed_rule_classes: &[],
                mandatory_provider: Some(NativeProvider::ConstraintValue),
            },
            PrerequisiteAttribute {
                name: "parents",
                labels: native.labels("parents"),
                allowed_rule_classes: &[],
                mandatory_provider: Some(NativeProvider::Platform),
            },
            PrerequisiteAttribute {
                name: "required_settings",
                labels: native.labels("required_settings"),
                allowed_rule_classes: &["config_setting"],
                mandatory_provider: None,
            },
        ],
        // rules/platform/ToolchainRule.java:57-111 (the NODEP `toolchain`
        // attribute is not a prerequisite).
        RuleKind::Native("toolchain") => vec![
            PrerequisiteAttribute {
                name: "toolchain_type",
                labels: label("toolchain_type"),
                allowed_rule_classes: &["toolchain_type"],
                mandatory_provider: Some(NativeProvider::ToolchainType),
            },
            PrerequisiteAttribute {
                name: "exec_compatible_with",
                labels: native.labels("exec_compatible_with"),
                allowed_rule_classes: &[],
                mandatory_provider: Some(NativeProvider::ConstraintValue),
            },
            PrerequisiteAttribute {
                name: "target_compatible_with",
                labels: native.labels("target_compatible_with"),
                allowed_rule_classes: &[],
                mandatory_provider: Some(NativeProvider::ConstraintValue),
            },
            // `target_settings`: only config_setting rules, no files, no
            // mandatory provider (ToolchainRule.java:97-103).
            PrerequisiteAttribute {
                name: "target_settings",
                labels: native.labels("target_settings"),
                allowed_rule_classes: &["config_setting"],
                mandatory_provider: None,
            },
        ],
        _ => Vec::new(),
    }
}

/// RuleContext.Builder.validateRuleDependency (analysis/RuleContext.java:2002-2093):
/// a rule prerequisite is accepted when its class is allowed, else when it
/// has the mandatory provider; otherwise both unfulfilled requirements are
/// joined (StringUtil.joinEnglishList with "and").
fn rule_dependency_error(
    attribute: &PrerequisiteAttribute,
    chain: &[Label],
    actual: &Label,
    actual_rule: &Rule,
    node: Option<&ConfiguredNode>,
) -> Option<String> {
    let mut unfulfilled = Vec::new();
    if !attribute.allowed_rule_classes.is_empty() {
        if attribute
            .allowed_rule_classes
            .contains(&actual_rule.rule_class_name())
        {
            return None;
        }
        unfulfilled.push(format!(
            "{} is misplaced here (expected {})",
            describe_with_aliases(
                chain,
                actual,
                &format!("{} rule", actual_rule.rule_class_name())
            ),
            join_english_list(attribute.allowed_rule_classes, "or")
        ));
    }
    if let Some(provider) = attribute.mandatory_provider {
        if node.is_some_and(|node| provider.provided_by(node)) {
            return None;
        }
        unfulfilled.push(format!(
            "'{}' does not have mandatory providers: '{}'",
            crate::rule_declarations::canonical_form(actual),
            provider.name()
        ));
    }
    (!unfulfilled.is_empty()).then(|| join_english_list(&unfulfilled, "and"))
}

/// StringUtil.joinEnglishList (util/StringUtil.java:54-73) with the Oxford
/// comma.
fn join_english_list<T: AsRef<str>>(choices: &[T], last: &str) -> String {
    let mut text = String::new();
    for (index, choice) in choices.iter().enumerate() {
        if index > 0 {
            let is_last = index + 1 == choices.len();
            if !is_last || index >= 2 {
                text.push(',');
            }
            if is_last {
                text.push(' ');
                text.push_str(last);
            }
            text.push(' ');
        }
        text.push_str(choice.as_ref());
    }
    if text.is_empty() {
        "nothing".to_owned()
    } else {
        text
    }
}

/// PlatformLookupUtil.hasPlatformInfo (skyframe/toolchains/PlatformLookupUtil.java:160-172):
/// the target's rule does not use toolchain resolution and its class
/// advertises PlatformInfo (`platform`, PlatformRule.java:53) or can have any
/// provider (`alias`, rules/Alias.java:76; label settings,
/// rules/LabelBuildSettings.java:98).
fn has_platform_info(rule: &Rule) -> bool {
    !uses_toolchain_resolution(rule)
        && matches!(
            rule.kind,
            RuleKind::Native("platform" | "alias" | "label_flag" | "label_setting")
        )
}

/// Rules whose configured target is an AliasConfiguredTarget: `alias`
/// (rules/Alias.java:43-56) and the LateBoundAlias build settings
/// label_flag/label_setting (rules/LateBoundAlias.java:47-79).
fn forwards(rule: &Rule) -> bool {
    matches!(
        rule.kind,
        RuleKind::Native("alias" | "label_flag" | "label_setting")
    )
}

/// AliasProvider.describeTargetWithAliases (analysis/AliasProvider.java:123-148):
/// `KIND 'L'`, or `alias 'A' referring to KIND 'L'[ through 'B' -> 'C']`.
fn describe_with_aliases(chain: &[Label], target: &Label, kind: &str) -> String {
    let target = crate::rule_declarations::canonical_form(target);
    let Some((first, rest)) = chain.split_first() else {
        return format!("{kind} '{target}'");
    };
    let mut text = format!(
        "alias '{}' referring to {kind} '{target}'",
        crate::rule_declarations::canonical_form(first)
    );
    if !rest.is_empty() {
        text.push_str(&format!(
            " through '{}'",
            rest.iter()
                .map(crate::rule_declarations::canonical_form)
                .collect::<Vec<_>>()
                .join("' -> '")
        ));
    }
    text
}

/// [`Engine::no_files_error`] over a looked-up target.
fn no_files_error_for(
    chain: &[Label],
    actual: &Label,
    target: Result<Target, String>,
) -> Result<Option<String>, String> {
    let misplaced = |kind: &str| {
        Some(format!(
            "{} is misplaced here (expected no files)",
            describe_with_aliases(chain, actual, kind)
        ))
    };
    Ok(match target? {
        Target::Source(path) if crate::observed_fs::symlink_metadata(&path).is_err() => {
            Some(format!(
                "{} '{}' does not exist",
                if actual.name.contains('.') {
                    "target"
                } else {
                    "rule"
                },
                crate::rule_declarations::canonical_form(actual)
            ))
        }
        Target::Source(_) => misplaced("source file"),
        Target::Output(..) => misplaced("generated file"),
        Target::Rule(_) => None,
    })
}

/// The configured targets of one plan, by key. Only looked up (never
/// iterated into output), so hashed: a `BTreeMap` compared three label
/// strings per tree level on ~663k lookups of `//src/beyondwork.ai/...`.
/// Shared (T3): a frozen walk's view holds them without a copy.
type ConfiguredNodes =
    Shared<HashMap<ConfiguredTargetKey, Arc<ConfiguredNode>, crate::fast_hash::FxBuildHasher>>;

/// The transition of a dependency edge.
#[derive(Clone, Debug, PartialEq, Eq)]
enum EdgeCfg {
    /// No transition: the parent's configuration.
    Target,
    /// ExecutionTransitionFactory for the default (`None`) or a named exec
    /// group: Starlark `cfg = "exec"`/`"host"`/`config.exec(...)`, genrule
    /// `tools` (rules/genrule/GenRuleBaseRule.java:89-92).
    Exec(Option<String>),
    /// NoConfigTransition: the `package_metadata` edges
    /// (analysis/BaseRuleClasses.java:291-297), analyzed in the no-config
    /// configuration (crate::config_registry::no_config).
    NoConfig,
    /// The Starlark `transition()` of the named attribute
    /// (StarlarkAttributeTransitionProvider; crate::starlark_transitions).
    Starlark(String),
}

/// Whether `edge` is a tool edge (TransitionFactory.isTool), as the cquery
/// capture records it: an exec edge, or a Starlark-transition edge whose
/// attribute's `cfg` is a composition with an exec or no-config element
/// (`config.exec().and_then(t)`).
fn edge_is_tool(rule: &Rule, edge: &Edge) -> bool {
    match &edge.cfg {
        EdgeCfg::Exec(_) => true,
        EdgeCfg::Starlark(attribute) => rule
            .custom
            .as_ref()
            .and_then(|custom| custom.schema.get(attribute))
            .is_some_and(|spec| spec.declaration.cfg.is_tool()),
        _ => false,
    }
}

/// Whether `edge` applies an exec transition: an exec edge, or a
/// Starlark-transition edge whose attribute's `cfg` composes one (which
/// needs the rule's execution platform).
fn edge_has_exec(rule: &Rule, edge: &Edge) -> bool {
    match &edge.cfg {
        EdgeCfg::Exec(_) => true,
        EdgeCfg::Starlark(attribute) => rule
            .custom
            .as_ref()
            .and_then(|custom| custom.schema.get(attribute))
            .is_some_and(|spec| spec.declaration.cfg.has_exec()),
        _ => false,
    }
}

/// A dependency edge of a configured rule: the label text, its attribute
/// and transition.
struct Edge {
    label: String,
    attribute: String,
    cfg: EdgeCfg,
}

/// The dependency edges of a configured (select-resolved) rule, in the
/// order of `rule.srcs` (Starlark attributes in name order,
/// crate::package::custom_dependency_labels), then genrule `tools`, then
/// the effective `package_metadata` (nonconfigurable, NoConfigTransition).
/// The implicit test-runner attributes of every Starlark test rule that
/// are analyzed without `--collect_code_coverage` (`--run_under` adds one,
/// [`RunUnderEdge`])
/// (StarlarkRuleClassFunctions.getTestBaseRule, analysis/starlark/StarlarkRuleClassFunctions.java:290-352):
/// all use the exec transition of the `test` exec group. `:coverage_report_generator`
/// is null without coverage (CoverageConfiguration.reportGenerator,
/// analysis/test/CoverageConfiguration.java:98-103), the run-under
/// attributes without a label `--run_under` (BaseRuleClasses.java:155-197;
/// Engine::rule_edges adds that edge).
pub(crate) const TEST_RUNNER_ATTRIBUTES: [(&str, &str); 7] = [
    ("$test_wrapper", "@@bazel_tools//tools/test:test_wrapper"),
    ("$xml_writer", "@@bazel_tools//tools/test:xml_writer"),
    ("$test_runtime", "@@bazel_tools//tools/test:runtime"),
    ("$test_setup_script", "@@bazel_tools//tools/test:test_setup"),
    (
        "$xml_generator_script",
        "@@bazel_tools//tools/test:test_xml_generator",
    ),
    (
        "$collect_coverage_script",
        "@@bazel_tools//tools/test:collect_coverage",
    ),
    (
        ":coverage_support",
        "@@bazel_tools//tools/test:coverage_support",
    ),
];

/// The late-bound `:coverage_report_generator` of a Starlark test rule
/// (StarlarkRuleClassFunctions.java:342-352, after `:coverage_support`):
/// CoverageConfiguration.reportGenerator, null unless the configuration
/// collects code coverage, then `--coverage_report_generator` (default
/// `@bazel_tools//tools/test:coverage_report_generator`, an alias of
/// `@remote_coverage_tools`' java_binary; an explicit one fails the command,
/// crate::coverage::Settings::check_native). Analyzed in the `test` exec
/// group's exec configuration like genuine's, so its packages are
/// transitive packages of the test (OSS corpus B94); the native coverage
/// report never runs it.
fn coverage_report_generator_edge(coverage: bool) -> Option<Edge> {
    coverage.then(|| Edge {
        label: crate::coverage::DEFAULT_REPORT_GENERATOR.to_owned(),
        attribute: ":coverage_report_generator".to_owned(),
        cfg: EdgeCfg::Exec(Some(crate::exec_groups::TEST_EXEC_GROUP_NAME.to_owned())),
    })
}

/// A LabelRunUnder's late-bound test-rule dependency (StarlarkRuleClassFunctions
/// .getTestBaseRule, analysis/starlark/StarlarkRuleClassFunctions.java:353-363;
/// BaseRuleClasses.java:155-197): `:run_under_exec_config` (exec transition
/// of the `test` exec group) or `:run_under_target_config`; both skip the
/// prerequisite validator (visibility, testonly).
#[derive(Clone, Debug)]
struct RunUnderEdge {
    label: Label,
    exec: bool,
}

/// The attribute names of the run_under edges.
const RUN_UNDER_ATTRIBUTES: [&str; 2] = [":run_under_exec_config", ":run_under_target_config"];

/// The loading-time test properties of a test rule (TestTargetProperties,
/// analysis/test/TestTargetProperties.java:81-135): size, timeout, the
/// taggable `flaky`/`local`, `tags` and the rule class; `None` for any other
/// rule. Never fails: `shard_count` is the plain value, unchecked (-1 when
/// unspecified or a select()); [`test_rule_info_of`] checks it.
/// Add the producer of `artifact` (a generated artifact; the workspace
/// status nodes left out) to a derivation root set (crate::snapshot::derive).
fn derive_note(ids: &mut BTreeSet<String>, artifact: &Artifact) {
    if let Some((id, _)) = &artifact.producer
        && !id.starts_with(crate::request::STATUS_ID_PREFIX)
        // (Most are there: one action produces many files.)
        && !ids.contains(id.as_str())
    {
        ids.insert(id.to_string());
    }
}

/// The planning tail's prune (plan_build_selected): the node positions of
/// `roots` and of every node's dependencies (`offsets` into one list, in
/// `all_dependencies` order), looked up in `position_of` on up to 16
/// threads. `None` when some id has no node (the caller walks by id then).
fn reachable_positions(
    nodes: &[PlannedAction],
    roots: &[&str],
    position_of: &crate::fast_hash::FxHashMap<&str, usize>,
    threads: usize,
) -> Option<(Vec<u32>, Vec<u32>, Vec<u32>)> {
    if nodes.len() >= u32::MAX as usize {
        return None;
    }
    let workers = threads.clamp(1, 16);
    let lookup = |id: &str| position_of.get(id).map(|position| *position as u32);
    let chunk = nodes.len().div_ceil(workers).max(1);
    let root_chunk = roots.len().div_ceil(workers).max(1);
    type Part = Option<(Vec<u32>, Vec<u32>)>;
    let (parts, root_parts): (Vec<Part>, Vec<Option<Vec<u32>>>) = std::thread::scope(|scope| {
        let lookup = &lookup;
        let handles: Vec<_> = nodes
            .chunks(chunk)
            .map(|slice| {
                scope.spawn(move || -> Part {
                    let mut lengths = Vec::with_capacity(slice.len());
                    let mut dependencies = Vec::new();
                    for node in slice {
                        let before = dependencies.len();
                        for dependency in node.all_dependencies() {
                            dependencies.push(lookup(dependency.action_id.as_str())?);
                        }
                        lengths.push((dependencies.len() - before) as u32);
                    }
                    Some((lengths, dependencies))
                })
            })
            .collect();
        let root_handles: Vec<_> = roots
            .chunks(root_chunk)
            .map(|slice| {
                scope.spawn(move || -> Option<Vec<u32>> {
                    slice.iter().map(|id| lookup(id)).collect()
                })
            })
            .collect();
        (
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap_or(None))
                .collect(),
            root_handles
                .into_iter()
                .map(|handle| handle.join().unwrap_or(None))
                .collect(),
        )
    });
    let mut root_positions = Vec::with_capacity(roots.len());
    for part in root_parts {
        root_positions.extend(part?);
    }
    let mut offsets = Vec::with_capacity(nodes.len() + 1);
    offsets.push(0u32);
    let mut dependencies = Vec::new();
    for part in parts {
        let (lengths, part) = part?;
        for length in lengths {
            let next = offsets.last().copied().unwrap_or(0).checked_add(length)?;
            offsets.push(next);
        }
        dependencies.extend(part);
    }
    Some((root_positions, offsets, dependencies))
}

/// The positions of the `items` matching `pred`, in order, found on up to
/// `threads` workers (plan B4: the planning tail's read-only scans).
fn positions_where<T: Sync>(
    items: &[T],
    threads: usize,
    pred: impl Fn(&T) -> bool + Sync,
) -> Vec<usize> {
    let workers = threads.clamp(1, 16);
    if workers == 1 || items.len() < 1024 {
        return (0..items.len())
            .filter(|position| pred(&items[*position]))
            .collect();
    }
    let chunk = items.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let pred = &pred;
        let handles: Vec<_> = items
            .chunks(chunk)
            .enumerate()
            .map(|(part, slice)| {
                scope.spawn(move || {
                    slice
                        .iter()
                        .enumerate()
                        .filter(|(_, item)| pred(item))
                        .map(|(position, _)| part * chunk + position)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// Drop `value` on the planning dropper thread (large planning structures
/// the coordinator no longer needs, plan B4); here when it cannot start.
/// Dropping frees memory and has no other effect on these values.
pub(crate) fn drop_elsewhere<T: Send + 'static>(value: T) {
    type Dropped = Box<dyn Send>;
    static DROPPER: std::sync::OnceLock<Option<std::sync::mpsc::Sender<Dropped>>> =
        std::sync::OnceLock::new();
    let sender = DROPPER.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::channel::<Dropped>();
        // (Starlark values among them drop recursively.)
        std::thread::Builder::new()
            .name("planning-drop".to_owned())
            .stack_size(crate::bazel_syntax::STARLARK_STACK)
            .spawn(move || {
                for dropped in receiver {
                    crate::debug_panic::at("drop");
                    drop(dropped);
                }
            })
            .ok()
            .map(|_| sender)
    });
    if let Some(sender) = sender {
        // Sent back (and so dropped here) when the thread is gone.
        drop(sender.send(Box::new(value)));
    }
}

/// Return the freed memory to the system ([`crate::alloc_arena::purge`])
/// on the planning dropper thread, after what was handed to it before
/// ([`drop_elsewhere`]); here when it cannot start. The purge only lowers
/// the resident set: the critical path does not wait for it.
pub(crate) fn purge_elsewhere() {
    struct PurgeOnDrop;
    impl Drop for PurgeOnDrop {
        fn drop(&mut self) {
            crate::alloc_arena::purge();
        }
    }
    drop_elsewhere(PurgeOnDrop);
}

/// One requested target's runfiles artifacts in the hidden top-level group
/// (plan B4, [`top_level_runfiles`]): the ones not listed yet for it, in
/// order, and the Files of all of them.
struct TopRunfiles {
    artifacts: Vec<Artifact>,
    taken: crate::fast_hash::FxHashSet<File>,
}

/// The runfiles artifacts each requested target (`actual_keys`, in label
/// order: the requested key and the key answering for it) adds to the
/// hidden top-level group, listed and resolved on `threads` workers:
/// Runfiles.getAllArtifacts resolved through the artifact index (read only)
/// and deduplicated against what the target already holds (its requested
/// and hidden artifacts). `None` for a target without runfiles or with a
/// File the index does not hold (the caller resolves those in order: a
/// workspace status file registers on first lookup).
fn top_level_runfiles(
    actual_keys: &[(ConfiguredTargetKey, ConfiguredTargetKey)],
    runfiles_info: &KeyMap<Arc<crate::runfiles::TargetRunfiles>>,
    index: &ArtifactIndex,
    requested: &[(ConfiguredTargetKey, Artifact)],
    hidden: &[(usize, Artifact)],
    owners: &KeyTable,
    threads: usize,
) -> Vec<Option<TopRunfiles>> {
    let mut held: crate::fast_hash::FxHashMap<
        &ConfiguredTargetKey,
        crate::fast_hash::FxHashSet<File>,
    > = Default::default();
    for (key, artifact) in requested {
        held.entry(key).or_default().insert(artifact.file());
    }
    for (owner, artifact) in hidden {
        held.entry(&owners.keys[*owner])
            .or_default()
            .insert(artifact.file());
    }
    // Requested labels are distinct (pattern expansion deduplicates them),
    // so is each one's key; a repeated key would have to see what the
    // earlier one added (`seen`): it is left to the caller's in-order path.
    let mut first = crate::fast_hash::FxHashSet::default();
    let repeated: Vec<bool> = actual_keys
        .iter()
        .map(|(key, _)| !first.insert(key))
        .collect();
    let list = |position: usize| -> Option<TopRunfiles> {
        if repeated[position] {
            return None;
        }
        let (key, actual_key) = &actual_keys[position];
        let runfiles = runfiles_info.get(actual_key)?;
        let held = held.get(key);
        let mut listed = TopRunfiles {
            artifacts: Vec::new(),
            taken: Default::default(),
        };
        for file in runfiles.default_runfiles().all_artifacts() {
            let artifact = index.get(&file)?;
            let file = artifact.file();
            if held.is_some_and(|held| held.contains(&file)) || !listed.taken.insert(file) {
                continue;
            }
            listed.artifacts.push(artifact.clone());
        }
        Some(listed)
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = threads.clamp(1, 16).min(actual_keys.len().max(1));
    let mut results: Vec<Option<TopRunfiles>> = Vec::new();
    results.resize_with(actual_keys.len(), || None);
    let parts: Vec<Vec<(usize, Option<TopRunfiles>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let position = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if position >= actual_keys.len() {
                            break;
                        }
                        done.push((position, list(position)));
                    }
                    done
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    for (position, listed) in parts.into_iter().flatten() {
        results[position] = listed;
    }
    results
}

/// The commit's check of a Starlark target's declared outputs (each below
/// its package's output directory, named like a target, without a source
/// subpackage or symlink on its way: validate_output_directory_in), the
/// first failure in declaration order. `context` gives the repository root
/// and ignored subdirectories, asked for once a declared file needs them.
fn validate_declared_outputs(
    label: &Label,
    output_root: &str,
    declared: &[File],
    context: &dyn Fn() -> Result<(PathBuf, Arc<IgnoredSubdirectories>), String>,
) -> Result<(), String> {
    let mut resolved: Option<(PathBuf, Arc<IgnoredSubdirectories>)> = None;
    let package_output = PathBuf::from(output_root).join(label.package_exec_path());
    let package = label.package_id();
    // The source directories on the outputs' ways, classified once per
    // target (a target declaring thousands of files in a few directories
    // stats each directory once); not while the analysis snapshot records
    // (every lookup is an observation).
    let mut directories = (!crate::observed_fs::recording()).then(DirectoryMemo::default);
    for file in declared {
        let short_name = Path::new(&file.path)
            .strip_prefix(&package_output)
            .map_err(|_| format!("output outside declaring package: {}", file.path))?;
        label.with_name(&short_name.to_string_lossy())?;
        let (root, ignored) = match &resolved {
            Some(resolved) => resolved,
            None => resolved.insert(context()?),
        };
        validate_output_directory_with(
            root,
            &package,
            &short_name.to_string_lossy(),
            ignored,
            directories.as_mut(),
            false,
        )?;
    }
    Ok(())
}

/// What [`validate_output_directory_with`] found at a source directory on
/// an output's way (a memo per target).
#[derive(Clone, Copy)]
enum DirectoryStep {
    Symlink,
    /// A regular file or a missing path: nothing below it is a subpackage.
    Stop,
    Subpackage,
    Continue,
}

type DirectoryMemo = crate::fast_hash::FxHashMap<PathBuf, DirectoryStep>;

fn validate_output_directory_in(
    root: &Path,
    package: &PackageId,
    out: &str,
    ignored: &IgnoredSubdirectories,
) -> Result<(), String> {
    validate_output_directory_with(root, package, out, ignored, None, true)
}

/// `subpackages`: whether a source subpackage on the way fails. A
/// predeclared output is a target of its package, so it must not cross
/// into a subpackage (PackageFunction's label-crossing check); a file a
/// Starlark implementation declares (`declare_file`/`declare_directory`)
/// is no target and Bazel does not check it (rules_js `js_run_binary(
/// out_dirs = ["public/build"])` beside `public/BUILD.bazel`, B8).
fn validate_output_directory_with(
    root: &Path,
    package: &PackageId,
    out: &str,
    ignored: &IgnoredSubdirectories,
    mut memo: Option<&mut DirectoryMemo>,
    subpackages: bool,
) -> Result<(), String> {
    let mut directory = root.join(&package.package);
    let mut relative = package.package.clone();
    let components = out.split('/').collect::<Vec<_>>();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        directory.push(component);
        if !relative.is_empty() {
            relative.push('/');
        }
        relative.push_str(component);
        let known = memo
            .as_deref()
            .and_then(|memo| memo.get(&directory).copied());
        let step = match known {
            Some(step) => step,
            None => {
                // An ignored directory is a deleted package, never a subpackage
                // (ContainingPackageLookupFunction).
                // So is an invalid package name (PackageLookupFunction.java:91-96).
                let directory_step = |directory: &Path| {
                    let subpackage = ignored.matching_entry(&relative).is_none()
                        && !crate::ignored::is_deleted_directory(directory)
                        && crate::label::is_valid_package_name(&relative)
                        && (crate::observed_fs::is_file(directory.join("BUILD.bazel"))
                            || crate::observed_fs::is_file(directory.join("BUILD")));
                    // No nested repositories in Bazel 9.3
                    // (LocalRepositoryLookupFunction.java:27-35).
                    if subpackage {
                        DirectoryStep::Subpackage
                    } else {
                        DirectoryStep::Continue
                    }
                };
                let step = match crate::observed_fs::symlink_metadata(&directory) {
                    // Bazel follows a symlinked source directory. Followed
                    // in a repository's published (immutable) tree where it
                    // lands in a published tree, its own or another
                    // repository's (B86: llvm-project's overlay links
                    // `libcxx/include` from `@llvm-raw`); elsewhere (the
                    // main repository) it stays an explicit gap.
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        match crate::observed_fs::canonicalize(&directory) {
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                DirectoryStep::Stop
                            }
                            Ok(resolved) if !crate::observed_fs::is_dir(&resolved) => {
                                DirectoryStep::Stop
                            }
                            Ok(resolved)
                                if crate::observed_fs::canonicalize(root).is_ok_and(|root| {
                                    crate::workspace::in_sibling_store_tree(&root, &resolved)
                                }) =>
                            {
                                directory_step(&directory)
                            }
                            _ => DirectoryStep::Symlink,
                        }
                    }
                    // Generated outputs inhabit another tree. A regular source file
                    // or missing path cannot contain a source subpackage boundary.
                    Ok(metadata) if !metadata.is_dir() => DirectoryStep::Stop,
                    Ok(_) => directory_step(&directory),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        DirectoryStep::Stop
                    }
                    Err(error) => {
                        return Err(format!(
                            "cannot inspect output package boundary {}: {error}",
                            directory.display()
                        ));
                    }
                };
                if let Some(memo) = memo.as_deref_mut() {
                    memo.insert(directory.clone(), step);
                }
                step
            }
        };
        match step {
            DirectoryStep::Symlink => {
                return Err(format!(
                    "output {out} has an unsupported symlink source-tree parent {}",
                    directory.display()
                ));
            }
            DirectoryStep::Stop => break,
            DirectoryStep::Subpackage if subpackages => {
                // ContainingPackageLookupValue
                // .getErrorMessageForLabelCrossingPackageBoundary (:63-97).
                let label = Label {
                    repository: package.repository.as_str().into(),
                    package: package.package.as_str().into(),
                    name: out.into(),
                };
                let containing = if package.repository.is_empty() {
                    relative.clone()
                } else {
                    format!("@@{}//{relative}", package.repository)
                };
                let prefix = if package.repository.is_empty() {
                    "//"
                } else {
                    ""
                };
                let rest = format!("{}/{out}", package.package);
                let rest = rest.strip_prefix(&format!("{relative}/")).unwrap_or(out);
                return Err(format!(
                    "Label '{label}' is invalid because '{containing}' is a subpackage; perhaps you meant to put the colon here: '{prefix}{containing}:{rest}'?"
                ));
            }
            DirectoryStep::Subpackage | DirectoryStep::Continue => {}
        }
    }
    Ok(())
}

fn test_rule_properties(rule: &Rule) -> Option<crate::test_command::TestRuleInfo> {
    use crate::custom_rule::AttrValue;
    use crate::test_command::{TestRuleInfo, TestSize, TestTimeout};
    let custom = rule.custom.as_ref()?;
    if !custom.declaration.builtin.kind.test {
        return None;
    }
    let target = &custom.declaration.builtin.target;
    let string = |name: &str| match target.attrs.get(name) {
        Some(AttrValue::String(value)) => Some(value.clone()),
        _ => None,
    };
    let boolean = |name: &str| matches!(target.attrs.get(name), Some(AttrValue::Bool(true)));
    // Loading validated size and timeout (RuleClass.checkForValidSizeAndTimeoutValues).
    let size = string("size")
        .and_then(|size| TestSize::parse(&size))
        .unwrap_or(TestSize::Medium);
    let timeout = string("timeout")
        .and_then(|timeout| TestTimeout::parse(&timeout))
        .unwrap_or(size.default_timeout());
    let shard_count = match target.attrs.get("shard_count") {
        Some(AttrValue::Int(count)) => *count,
        _ => -1,
    };
    Some(TestRuleInfo {
        rule_class: target.rule_class.clone(),
        size,
        timeout,
        flaky: boolean("flaky"),
        shard_count,
        local: boolean("local"),
        tags: target.tags.clone(),
    })
}

/// A test rule's Rule.getRuleTags (packages/Rule.java:752-765), what its
/// TestTagsProvider carries (analysis/RuleConfiguredTargetBuilder.java:189-192);
/// `None` for any other rule. Tags only: no shard_count is read.
fn rule_tags_of(rule: &Rule) -> Option<BTreeSet<String>> {
    test_rule_properties(rule).map(|info| info.rule_tags())
}

/// How [`test_rule_info_of`] treats a select() in `shard_count`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShardSelect {
    /// The native test runner needs the shard count of a test it runs
    /// (`test`, `run` of a test): an explicit error.
    Reject,
    /// The target pattern phase's TestFilter reads no shard count
    /// (pkgcache/TestFilter.java:59-80): -1 stands in for it.
    Ignore,
}

/// The test properties of a test rule ([`test_rule_properties`]) with
/// RuleConfiguredTargetBuilder.initializeTestProvider's shard_count checks
/// (analysis/RuleConfiguredTargetBuilder.java:470-484) and its location;
/// `None` for any other rule.
fn test_rule_info_of(
    label: &Label,
    rule: &Rule,
    shard_select: ShardSelect,
) -> Result<Option<(crate::test_command::TestRuleInfo, Option<String>)>, String> {
    use crate::custom_rule::AttrValue;
    let Some(info) = test_rule_properties(rule) else {
        return Ok(None);
    };
    let Some(custom) = &rule.custom else {
        return Ok(None);
    };
    let target = &custom.declaration.builtin.target;
    if shard_select == ShardSelect::Reject && target.configurable.contains_key("shard_count") {
        return Err(located(
            rule.location.as_deref(),
            format!(
                "{label}: a select() in shard_count is not supported by the native test runner"
            ),
        ));
    }
    if shard_select == ShardSelect::Reject
        && let Some(AttrValue::Int(count)) = target.attrs.get("shard_count")
    {
        let attribute_error = |message: &str| {
            located(
                rule.location.as_deref(),
                format!(
                    "in shard_count attribute of {} rule {}: {message}",
                    target.rule_class,
                    crate::rule_declarations::canonical_form(label)
                ),
            )
        };
        if *count < 0 {
            return Err(attribute_error("Must not be negative."));
        }
        if *count > 50 {
            return Err(attribute_error(
                "Having more than 50 shards is indicative of poor test organization. Please reduce the number of shards.",
            ));
        }
    }
    Ok(Some((info, rule.location.clone())))
}

/// The tags a test_suite filters a test rule with (TestTargetUtils
/// .filterTests, packages/TestTargetUtils.java:95-117, and
/// TestSuiteImplicitTestsAccumulator.processRule :71-90): its `tags` plus
/// its `size`; `None` for a rule that is no test rule.
fn test_suite_filter_tags(rule: &Rule) -> Option<BTreeSet<String>> {
    use crate::custom_rule::AttrValue;
    let custom = rule.custom.as_ref()?;
    if !custom.declaration.builtin.kind.test {
        return None;
    }
    let target = &custom.declaration.builtin.target;
    // Loading validated the size (RuleClass.checkForValidSizeAndTimeoutValues).
    let size = match target.attrs.get("size") {
        Some(AttrValue::String(size)) => crate::test_command::TestSize::parse(size),
        _ => None,
    }
    .unwrap_or(crate::test_command::TestSize::Medium);
    let mut tags: BTreeSet<String> = target.tags.iter().cloned().collect();
    tags.insert(size.name().to_owned());
    Some(tags)
}

/// The label texts of an aspect attribute's value (its default; parameters
/// are never labels): the dependencies of the aspect's own attributes,
/// resolved from the aspect's `.bzl` package.
/// The [`Engine::aspect_attribute_configurations`] memo name of the
/// attributes of `owner` in an application of `main`: the aspect's identity
/// for its own attributes, `owner@main` for a base aspect's (resolved over
/// the main aspect's execution platforms).
fn aspect_attribute_memo_name(
    owner: &crate::aspects::AspectDefinition,
    main: &crate::aspects::AspectDefinition,
) -> String {
    if owner.identity == main.identity {
        owner.identity.clone()
    } else {
        format!("{}@{}", owner.identity, main.identity)
    }
}

fn aspect_attribute_labels(spec: &crate::custom_rule::AttrSpec) -> Vec<String> {
    match &spec.default {
        crate::custom_rule::AttrValue::Label(Some(label)) => vec![label.clone()],
        crate::custom_rule::AttrValue::Labels(labels) => labels.clone(),
        _ => Vec::new(),
    }
}

fn dependency_edges(rule: &Rule) -> Vec<Edge> {
    let mut edges = attribute_edges(rule);
    edges.extend(rule.package_metadata.iter().map(|label| Edge {
        label: label.clone(),
        attribute: "package_metadata".to_owned(),
        cfg: EdgeCfg::NoConfig,
    }));
    edges
}

/// The native rule classes whose rule transition is NoConfigTransition
/// (ConstraintSettingRule.java:42, ConstraintValueRule.java:41): their
/// configured targets live in the no-config configuration, where aspects
/// never apply (AspectFunction.java:296-305: NonApplicableAspect).
fn no_config_rule_class(rule: &Rule) -> bool {
    rule.custom.is_none()
        && matches!(
            rule.kind,
            RuleKind::Native("constraint_setting" | "constraint_value")
        )
}

fn attribute_edges(rule: &Rule) -> Vec<Edge> {
    let edge = |label: &str, attribute: &str, cfg: EdgeCfg| Edge {
        label: label.to_owned(),
        attribute: attribute.to_owned(),
        cfg,
    };
    if let Some(custom) = &rule.custom {
        let mut edges = Vec::new();
        for (name, value) in &custom.attrs {
            let cfg = match custom.schema.get(name).map(|spec| &spec.declaration.cfg) {
                Some(crate::rule_declarations::Cfg::Exec(group)) => EdgeCfg::Exec(
                    group
                        .clone()
                        // The default exec group by name
                        // (DeclaredExecGroup.DEFAULT_EXEC_GROUP_NAME).
                        .filter(|group| group != "default-exec-group"),
                ),
                Some(cfg) if cfg.is_split() => EdgeCfg::Starlark(name.clone()),
                _ => EdgeCfg::Target,
            };
            // As crate::package::custom_dependency_labels, per attribute.
            match value {
                crate::custom_rule::AttrValue::Label(Some(label)) => {
                    edges.push(edge(label, name, cfg));
                }
                crate::custom_rule::AttrValue::Labels(labels) => {
                    edges.extend(labels.iter().map(|label| edge(label, name, cfg.clone())));
                }
                crate::custom_rule::AttrValue::LabelKeyedStringDict(entries) => {
                    edges.extend(
                        entries
                            .iter()
                            .map(|(label, _)| edge(label, name, cfg.clone())),
                    );
                }
                // DictType.visitLabels (packages/Type.java:504-514): label values.
                crate::custom_rule::AttrValue::StringKeyedLabelDict(entries) => {
                    edges.extend(
                        entries
                            .iter()
                            .map(|(_, label)| edge(label, name, cfg.clone())),
                    );
                }
                crate::custom_rule::AttrValue::LabelListDict(entries) => {
                    edges.extend(
                        entries
                            .iter()
                            .flat_map(|(_, labels)| labels.iter())
                            .map(|label| edge(label, name, cfg.clone())),
                    );
                }
                _ => {}
            }
        }
        // The built-in `toolchains` attribute (StarlarkRuleClassFunctions.java:165-168):
        // TemplateVariableInfo prerequisites in the target configuration.
        edges.extend(
            custom
                .declaration
                .builtin
                .target
                .labels("toolchains")
                .iter()
                .map(|label| edge(label, "toolchains", EdgeCfg::Target)),
        );
        return edges;
    }
    let mut edges = rule
        .srcs
        .iter()
        .map(|label| edge(label, "srcs", EdgeCfg::Target))
        .collect::<Vec<_>>();
    if let (RuleKind::Genrule, Some(native)) = (&rule.kind, &rule.native) {
        edges.extend(
            native
                .labels("tools")
                .iter()
                .map(|label| edge(label, "tools", EdgeCfg::Exec(None))),
        );
        // GenRuleBaseRule.java:322-333: TemplateVariableInfo and/or
        // toolchain_type prerequisites, in the target configuration.
        edges.extend(
            native
                .labels("toolchains")
                .iter()
                .map(|label| edge(label, "toolchains", EdgeCfg::Target)),
        );
    }
    edges
}

/// The planned actions of a build and the requested targets' artifacts.
/// The ToolchainCollection of one aspect in one configuration (the
/// aspect's own toolchain contexts, AspectFunction.
/// getUnloadedToolchainContextsInputs, AspectFunction.java:811-838): its
/// default exec group's context and its declared and automatic exec groups.
#[derive(Clone, Debug, Default)]
struct AspectToolchains {
    /// The default exec group's resolved context; `None` when resolution
    /// needed no platform (the lazy default host platform) or the
    /// configuration resolves no toolchains (a platform's tree).
    default: Option<UnloadedToolchainContext>,
    groups: crate::exec_groups::TargetExecGroups,
    /// Query-only IDs of ToolchainResolution's direct configured deps. Shared
    /// by applications that reuse this context, never provider/graph copies.
    cquery_dependencies: Vec<u32>,
}

/// The provider map one aspect application returned (AspectValue's
/// ConfiguredAspect.getProviders).
type AspectProviders = BTreeMap<String, starlark::values::OwnedFrozenValue>;

/// The applications of one dependency's aspect collection, in application
/// order: each application's key and providers.
type AspectApplications = Vec<(crate::aspects::AspectApplicationKey, AspectProviders)>;

type BuildPlan = (
    Vec<PlannedAction>,
    Vec<(ConfiguredTargetKey, Artifact)>,
    Vec<(String, Label, Vec<Artifact>)>,
    // The targets that print a build result with their displayed artifacts
    // (BuildResultPrinter.outputTargets; crate::request::PlannedRequest
    // ::results).
    Vec<(Label, Vec<Artifact>)>,
);

/// The analyzed rules of a build in analysis (postorder) order, each with
/// its configured target key (the configuration it was analyzed in).
type Plan = Vec<(ConfiguredTargetKey, Arc<Rule>)>;

/// The owned, `Send` inputs of one custom rule's pure analysis (the
/// compute boundary, review §1.7): the rule with its rule context
/// prepared by the coordinator (toolchain/exec-group contexts, ctx
/// surface, C++ fragment view, target platform), the resolved
/// dependency targets, output naming, the fetched-only repository set
/// and the loaded-function registry. Nothing in it borrows the
/// engine; `Engine::compute_target` touches nothing else.
struct ComputeSnapshot {
    rule: Rule,
    dependency_targets: BTreeMap<String, DependencyTarget>,
    output_root: String,
    action_owner: String,
    action_env: Arc<crate::action_env::ActionEnvironment>,
    runfiles: crate::runfiles_tree::RunfilesOptions,
    /// ConfiguredOutputs.path_mapping.
    path_mapping: crate::path_mapping::Policy,
    loaded_functions: Arc<crate::analysis_runtime::LoadedFunctions>,
    repositories: Arc<RepositorySet>,
    /// ConfiguredOutputs.run_under.
    run_under: Option<Arc<analysis::RunUnderPrerequisite>>,
    /// ConfiguredOutputs.allow_analysis_failures.
    allow_analysis_failures: bool,
    /// ConfiguredOutputs.evaluating_for_analysis_test.
    evaluating_for_analysis_test: bool,
    /// ConfiguredOutputs.retain_actions.
    retain_actions: bool,
    /// ConfiguredOutputs.tool_configuration.
    tool_configuration: bool,
    /// ConfiguredOutputs.views_key: the configured target's key.
    views_key: ConfiguredTargetKey,
    /// ConfiguredOutputs.prerequisite_failures.
    prerequisite_failures: Vec<String>,
}

/// The compute of one custom rule: the analysis result (or error) and
/// the implementation's buffered `print()` lines, in order. The lines
/// are emitted by the commit (review §1.8); a discarded attempt's
/// lines are dropped with it.
struct ComputeOutcome {
    analyzed: Result<analysis::AnalysisResult, String>,
    /// The targets whose `Target.actions` views the implementation asked
    /// for (its error is the NEEDS_VIEWS sentinel; crate::target_views).
    wanted_views: Vec<crate::target_actions::Wanted>,
    printed: Vec<String>,
    /// The pure part of the target's runfiles support, computed by the
    /// analysis worker after the implementation (P3): `None` computes it
    /// at the commit, as sequentially.
    runfiles: Option<RunfilesPrecomputed>,
    /// The commit's check of the declared outputs' source-tree parents
    /// (validate_declared_outputs), made by the analysis worker after the
    /// implementation (plan B): `None` checks them at the commit.
    outputs_checked: Option<Result<(), String>>,
    /// S1: the commit delta the analysis worker built after the
    /// implementation (`None`: built at the commit, on the coordinator).
    delta: Option<Box<delta::WorkerDelta>>,
    /// The implementation asked for a deferred target platform
    /// (crate::platforms::note_deferred_read): its commit resolves it.
    platform_read: bool,
    /// `BAZEL_RS_ANALYSIS_ORDER=genuine`: `printed` was written when the
    /// worker's job finished (with the job's other console writes, one
    /// block); the commit only tracks it.
    streamed: bool,
}

/// What plan_runfiles_support computes from the target's own runfiles and
/// transitive repositories alone (RunfilesPrecomputed::compute): the repo
/// mapping manifest's content and the runfiles tree mapping with its
/// conflicts.
#[derive(Clone)]
struct RunfilesPrecomputed {
    content: Result<Vec<u8>, String>,
    mapping: crate::runfiles::RunfilesMapping,
    conflicts: Vec<String>,
}

impl RunfilesPrecomputed {
    /// `None` when the target has no runfiles support (nothing to plan).
    fn compute(
        target: &crate::runfiles::TargetRunfiles,
        transitive: &BTreeSet<String>,
        repositories: &RepositorySet,
        options: &crate::runfiles_tree::RunfilesOptions,
    ) -> Option<Self> {
        let files_to_run = target.files_to_run.as_ref()?;
        let (Some(runfiles), Some(_), Some(repo_mapping)) = (
            files_to_run.runfiles(),
            files_to_run.executable(),
            files_to_run.repo_mapping_manifest(),
        ) else {
            return None;
        };
        let content = crate::runfiles_tree::repo_mapping_manifest(
            runfiles,
            transitive,
            &|repository: &str| repositories.mapping(repository),
            options.compact_repo_mapping,
        );
        let mut conflicts = Vec::new();
        let mapping = runfiles.runfiles_inputs(Some(repo_mapping), Some(&mut conflicts));
        Some(Self {
            content,
            mapping,
            conflicts,
        })
    }
}

/// What Engine::custom_dependencies computes for a Starlark rule.
struct CustomDependencies {
    labels: Vec<(Label, ConfigId, String, String)>,
    edge_aspects: BTreeMap<String, Vec<std::sync::Arc<crate::aspects::AspectDefinition>>>,
    exec_groups: Option<crate::exec_groups::TargetExecGroups>,
}

/// One plan entry after prepare (the P1 split of plan_target): the
/// coordinator-computed context of the target, with the kind deciding
/// what compute and commit do.
struct PreparedTarget {
    key: ConfiguredTargetKey,
    config: ConfigId,
    output_root: String,
    action_env: Arc<crate::action_env::ActionEnvironment>,
    action_owner: String,
    exec_config: ConfigId,
    main_ignored: Arc<IgnoredSubdirectories>,
    /// The transitive repository closure of the target's dependency
    /// edges (Starlark rules refine it from their resolved
    /// dependencies; the commit inserts it). Shared with what a worker
    /// publishes of it (`PlannedResults`): one copy.
    transitive: Arc<BTreeSet<String>>,
    kind: PreparedKind,
}

enum PreparedKind {
    /// A package group: committed directly, no compute.
    PackageGroup,
    /// A native rule (genrule, filegroup, platforms, aliases): its
    /// analysis stays coordinator-side (P3 dispatches custom rules
    /// only; native runs inline).
    Native,
    /// A custom rule (boxed: the snapshot dominates the enum's size):
    /// `snapshot` feeds the compute, `action_execution` the commit's
    /// execution-platform table. The commit resolves every File through
    /// the build's `artifact_index` (W1b). The plan's own rule (a
    /// parameter of commit) serves the commit.
    Custom(Box<CustomPrepared>),
}

struct CustomPrepared {
    snapshot: ComputeSnapshot,
    action_execution: Vec<crate::exec_groups::ActionExecution>,
}

/// The worker stack size for parallel package loading (review §1.6):
/// Rust's 2 MiB default overflows where the 8 MiB main thread works
/// (Starlark evaluation, depset flattening, JSON); 16
/// MiB is comfortable.
const LOADING_WORKER_STACK: usize = 16 << 20;

/// The `BAZEL_RS_LOADING_JITTER` roll of unit `index` on worker `worker`
/// (P2's pattern-loading workers and crate::prefetch's alike).
pub(crate) fn loading_jitter_roll(index: u64, worker: u64) -> u64 {
    splitmix64(index << 32 ^ worker)
}

/// The `BAZEL_RS_LOADING_JITTER` hidden test hook's bound in milliseconds
/// (0: off).
pub(crate) fn loading_jitter_millis() -> u64 {
    std::env::var("BAZEL_RS_LOADING_JITTER")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// `splitmix64`: reproducible pseudo-random worker jitter (no rand
/// dependency).
fn splitmix64(mut state: u64) -> u64 {
    state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The compute-boundary types are `Send`: P1 has no threads, but the
/// types must already admit P3's workers (review §1.7). Asserted by
/// `compute_boundary_types_are_send` (tests) — the proof function is
/// dead code outside them by design.
#[allow(dead_code)]
fn compute_boundary_is_send() {
    fn send<T: Send>() {}
    send::<ComputeSnapshot>();
    send::<ComputeOutcome>();
}

/// StarlarkBuildSettingsDetailsValue: the details of each setting a
/// transition references, keyed by the label as referenced.
type TransitionDetails = BTreeMap<Label, crate::starlark_transitions::SettingDetail>;

/// A loaded build-setting candidate (verifyBuildSettingsAndGetAliases).
enum SettingTarget {
    Alias(Label),
    Setting(crate::starlark_transitions::SettingDetail),
}

/// The key of the Starlark transition cache: the transition, the source
/// configuration and a digest of the target and attribute values the
/// transition reads (StarlarkTransitionCache.Key,
/// analysis/config/StarlarkTransitionCache.java:189-225: the transition
/// instance encapsulates the target's attributes).
type TransitionCacheKey = (u64, ConfigId, [u8; 32]);

type TransitionConfigurations = Arc<[(String, ConfigId)]>;

enum EdgeConfigurations {
    One(ConfigId),
    Transition(TransitionConfigurations),
}

impl EdgeConfigurations {
    fn ids(&self) -> impl Iterator<Item = ConfigId> + '_ {
        let (one, branches): (Option<ConfigId>, &[(String, ConfigId)]) = match self {
            Self::One(id) => (Some(*id), &[]),
            Self::Transition(branches) => (None, branches),
        };
        one.into_iter().chain(branches.iter().map(|(_, id)| *id))
    }
}

#[derive(Debug, Default)]
pub struct BuildSummary {
    /// The requested targets' artifacts at their executed paths (the
    /// `LABEL<TAB>PATH` result lines, crate::main's
    /// `BAZEL_RS_RESULT_LINES=1`).
    pub outputs: Vec<(Label, PathBuf)>,
    /// `Target LABEL up-to-date:` results (BuildResultPrinter
    /// .outputTargets) with the displayed paths (in the output tree), after
    /// an execution phase.
    pub results: Vec<(Label, Vec<PathBuf>)>,
    /// `Target LABEL failed to build` (--keep_going).
    pub failed_targets: Vec<Label>,
    /// Successfully analyzed incompatible roots skipped by platform policy.
    pub skipped_targets: Vec<Label>,
    /// `Aspect NAME of LABEL up-to-date:` reports (BuildResultPrinter
    /// .outputAspects, :312-332), in aspect order, with the displayed paths
    /// (in the output tree).
    pub aspects: Vec<(String, Label, Vec<PathBuf>)>,
    pub executed: usize,
    pub cache_hits: usize,
    /// Actions whose outputs came from the remote cache (crate::remote_cache).
    pub remote_hits: usize,
    /// A build without `--keep_going` stopped at a failed action, already
    /// reported (crate::action_console): the results print, then the build
    /// fails.
    pub action_failed: bool,
    /// With [`Self::action_failed`], the failed actions' errors (`test`
    /// names the tests they failed to build, FAILED TO BUILD).
    pub action_errors: Vec<String>,
    /// The requested targets a failed action kept from completing (B108:
    /// their own, or a dependency's — their runfiles' included): `test`
    /// reports such a test FAILED TO BUILD, the others it never ran NO
    /// STATUS.
    pub failed_to_build: BTreeSet<Label>,
}

/// A target pattern evaluation failure (`Engine::expand_pattern`).
#[derive(Clone, Debug)]
pub(crate) enum PatternError {
    /// A TargetParsingException raised while evaluating a parsed pattern
    /// (`no targets found beneath`, a path that names no target); syntax
    /// errors are crate::target_pattern::parse's.
    Parsing(String),
    /// Resolving the pattern's repository, or loading a package or target it
    /// names, failed.
    Loading(String),
}

impl PatternError {
    pub(crate) fn into_message(self) -> String {
        match self {
            PatternError::Parsing(message) | PatternError::Loading(message) => message,
        }
    }
}

/// The TargetPatternPhaseKey options of [`Engine::target_pattern_phase`].
pub struct TargetPatternPhaseOptions<'a> {
    /// The `test` command (TargetPatternPhaseKey.getDetermineTests).
    pub determine_tests: bool,
    /// `--build_tests_only`.
    pub build_tests_only: bool,
    /// `--[no]expand_test_suites` (LoadingOptions, default true).
    pub expand_test_suites: bool,
    /// The command-line TestFilter (`--test_tag_filters`,
    /// `--test_size_filters`, ...; crate::test_command::TestOptions::accepts).
    pub test_filter: &'a dyn Fn(&crate::test_command::TestRuleInfo) -> bool,
    /// `--build_tag_filters` (LoadingOptions.buildTagFilterList).
    pub build_tag_filters: &'a [String],
}

/// The TargetPatternPhaseValue of `build`/`test`.
#[derive(Debug, Default)]
pub struct TargetPatternPhase {
    /// The targets to analyze and build (test suites expanded).
    pub build: Vec<Label>,
    /// `test`: the tests to run.
    pub tests: Option<Vec<Label>>,
    /// determineTests found tests but the test filters dropped every one
    /// (`All specified test targets were excluded by filters`).
    pub all_excluded: bool,
    /// The test-suite expansion error events, in report order.
    pub errors: Vec<String>,
    /// An expansion of the tests to run failed (TargetPatternPhaseValue
    /// .hasError: `command succeeded, but there were errors parsing the
    /// target pattern`, BuildView.java:764-768).
    pub pattern_error: bool,
    /// An expansion of the targets to build failed (hasPostExpansionError:
    /// `command succeeded, but there were loading phase errors`, :770-775).
    pub post_expansion_error: bool,
    /// `--keep_going`: the loading errors of the wildcard packages skipped,
    /// in loading order (reported before `Target pattern parsing failed.`).
    pub loading_errors: Vec<String>,
    /// `--keep_going`: `Skipping 'PATTERN': MESSAGE` for each pattern that
    /// failed to parse or to evaluate (getTargetsToBuild, :300-335).
    pub skipped: Vec<String>,
}

/// The failures of a keep-going pattern expansion ([`Engine::select_keep_going`]).
#[derive(Default)]
struct PatternFailures {
    loading: Vec<String>,
    skipped: Vec<String>,
}

/// The TestExpansionValues of one target pattern phase: each suite's tests
/// and error flag, and the error events reported (once each).
#[derive(Default)]
struct TestExpansions {
    values: HashMap<Label, (BTreeSet<Label>, bool)>,
    events: Vec<String>,
}

/// A directory on a source file's path (`Engine::source_target`), probed
/// once per invocation: while the analysis snapshot records, with what the
/// probe observed, replayed by every hit (the memo rule of
/// docs/ANALYSIS_SNAPSHOT_RECORDING.md: a hit records what the miss did).
#[derive(Clone, Debug)]
pub(crate) struct SourceDirProbe {
    pub(crate) found: DirProbe,
    /// Probed while recording: its observations (an entry probed outside
    /// the recording window is probed again inside it).
    pub(crate) recorded: Option<Option<Arc<crate::observed_fs::Captured>>>,
}

/// A source file's resolution kept for later lookups: what it found and
/// recorded. A symlinked source (`Engine::source_target`'s
/// `linked_sources`; `prepare::SharedPrepare::source` keeps any per walk)
/// was resolved under the link policy whose materialized roots are
/// `roots`: it is the answer of every later lookup while the policy still
/// holds that very list ([`RepositorySet::link_roots`]: roots are only
/// added, each addition a new list), as the source-directory probes are
/// kept for the invocation. A hit replays what the lookup observed.
#[derive(Clone, Debug)]
pub(crate) struct SourceLookup {
    pub(crate) path: PathBuf,
    pub(crate) side: SourceSide,
    /// `None`: no link on the way (a stable source, whatever the roots).
    pub(crate) roots: Option<Arc<crate::source_links::RootList>>,
    /// Looked up while recording: its observations (as
    /// [`SourceDirProbe::recorded`]).
    pub(crate) recorded: Option<Option<Arc<crate::observed_fs::Captured>>>,
}

/// Whether a source lookup may be kept for later ones
/// ([`SourceLookup`]): it raised no repository sentinel, took no
/// order-dependent link decision (a hop into another repository's root:
/// counted on any thread, `repository_demand::order_dependent_notes`, so a
/// no-demand thread's later lookup notes it again) and observed nothing
/// whose effect depends on the order it reaches the recording in (a taint,
/// a supersession).
pub(crate) struct LinkedClean {
    sentinels: u64,
    notes: u64,
}

impl LinkedClean {
    pub(crate) fn begin() -> Self {
        Self {
            sentinels: crate::repository_demand::sentinels_raised(),
            notes: crate::repository_demand::order_dependent_notes(),
        }
    }

    pub(crate) fn end(self, recorded: Option<&Option<Arc<crate::observed_fs::Captured>>>) -> bool {
        crate::repository_demand::order_dependent_notes() == self.notes
            && crate::repository_demand::sentinels_raised() == self.sentinels
            && recorded
                .and_then(Option::as_ref)
                .is_none_or(|captured| captured.order_free())
    }
}

/// What [`SourceDirProbe`] found.
#[derive(Clone, Debug)]
pub(crate) enum DirProbe {
    Missing,
    Error(String),
    Dir { symlink: bool, boundary: bool },
}

/// The aspect attribute configurations per (target, aspect).
type AspectAttributeConfigs =
    BTreeMap<(ConfiguredTargetKey, String), Arc<BTreeMap<String, TransitionConfigurations>>>;

/// A table phase 1 fills and phase 2 reads (T3, docs/EVALUATOR.md): cloned
/// by reference, so a frozen walk's view of the engine shares it instead
/// of copying it; the first write after a clone copies it
/// (`Arc::make_mut`).
#[derive(Default)]
struct Shared<T>(Arc<T>);

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// (No `RefUnwindSafe` bound: the tables hold `Arc<Rule>` / `Arc<Package>`
/// whose interior memo cells every clone shared before `Shared` too; what
/// a table holds by value is plain data.)
impl<T: Clone> std::ops::DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        if Arc::strong_count(&self.0) > 1 && crate::plan_timings::enabled() {
            note_shared_copy(std::any::type_name::<T>());
        }
        Arc::make_mut(&mut self.0)
    }
}

/// BAZEL_RS_TIMING: the [`Shared`] tables copied by a write while shared
/// (`PERF-SHARED copies`).
static SHARED_COPIES: std::sync::Mutex<BTreeMap<&'static str, u64>> =
    std::sync::Mutex::new(BTreeMap::new());

/// BAZEL_RS_TIMING: a frozen walk runs (its copies are counted apart).
static IN_FROZEN_WALK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn note_shared_copy(table: &'static str) {
    let walk = IN_FROZEN_WALK.load(std::sync::atomic::Ordering::Relaxed);
    let table: &'static str = if walk {
        Box::leak(format!("walk:{table}").into_boxed_str())
    } else {
        table
    };
    *SHARED_COPIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(table)
        .or_default() += 1;
}

/// The `PERF-SHARED copies` line.
pub(crate) fn report_shared_copies() {
    let copies = SHARED_COPIES.lock().unwrap_or_else(|e| e.into_inner());
    if !copies.is_empty() {
        crate::snapshot::diag::line_fmt(format_args!(
            "PERF-SHARED copies {}",
            copies
                .iter()
                .map(|(table, count)| format!("{table}={count}"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || *self.0 == *other.0
    }
}

impl<T: PartialEq> PartialEq<T> for Shared<T> {
    fn eq(&self, other: &T) -> bool {
        *self.0 == *other
    }
}

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self(Arc::new(value))
    }
}

pub struct Engine {
    repositories: Arc<RepositorySet>,
    packages: Shared<BTreeMap<PackageId, Arc<Package>>>,
    /// `--loading_phase_threads` (LoadingPhaseThreadsOption.java: "auto",
    /// which expands to the number of available processors; §3 P2 of the
    /// parallel-analysis review): the worker pool size for parallel
    /// package loading. 1 keeps loading fully sequential.
    loading_phase_threads: usize,
    /// M5: nesting depth of `analyze_key` (plan_timings::PlanStage::Analyze
    /// outermost attribution); untouched unless BAZEL_RS_TIMING=1.
    analyze_depth: usize,
    /// Phase-1 package prefetch (crate::prefetch): background workers
    /// loading the packages analysis is about to demand, alive during a
    /// build's phase-1 analysis when `loading_phase_threads` > 1. Units are
    /// committed by `load_package` at the sequential demand point.
    prefetch: Option<crate::prefetch::Prefetcher>,
    /// The rules whose labels phase-1 prefetch already queued (lookups
    /// only).
    prefetch_followed: HashSet<Label>,
    /// The target and host platforms of the first toolchain resolution
    /// while phase-1 prefetch runs (`prefetch_compatible_toolchain`).
    prefetch_platforms: Option<(Arc<PlatformInfo>, Arc<PlatformInfo>)>,
    /// W7: the process exits when the command ends (the CLI sets it):
    /// state a finished command never reads again is left to the OS
    /// instead of being torn down (`set_skip_teardown`).
    skip_teardown: bool,
    /// Opt-in configured-query capture. Ordinary builds retain no query graph.
    cquery_capture: Option<cquery::Capture>,
    /// `cquery --output=files`: the graph also records each configured
    /// target's important output files (a separate analysis key).
    cquery_files: bool,
    /// `cquery --output=build`: the graph records each rule's BUILD block.
    cquery_build: bool,
    /// `cquery --output=transitions`: the graph records transition facts.
    cquery_transitions: bool,
    /// `cquery --show_config_fragments`: the graph records required fragments.
    cquery_fragments: bool,
    /// aquery: the cquery capture also plans every action, and the planned
    /// actions with their owners are kept (crate::engine::aquery).
    aquery_capture: Option<aquery::Capture>,
    /// Each action owner's console identity (crate::action_console::owner),
    /// recorded as its configured target or aspect application is analyzed
    /// and stamped on the planned actions it owns.
    console_owners: crate::fast_hash::FxHashMap<String, crate::shared_path::SharedPath>,
    /// BAZEL_RS_ANALYSIS_ORDER=genuine: the entry analyzed again at its
    /// turn whose prints its job wrote already (parallel::buffer's
    /// `redo_at_turn`): its commit tracks them, writes none.
    streamed_redo: Option<ConfiguredTargetKey>,
    /// BAZEL_RS_ANALYSIS_ORDER=genuine: a walk failed fast with jobs still
    /// running; the analysis pool stops without joining them.
    abandon_analysis_workers: bool,
    /// `.bzl` labels whose buffered top-level print lines the coordinator
    /// already emitted (one emission per evaluated module, review §1.4);
    /// lookups only, never iterated.
    emitted_bzl_prints: crate::fast_hash::FxHashSet<Label>,
    // N44 hash maps/sets (declared_inputs, source_targets, analyzed_sources)
    // answer lookups only and are never iterated: output order must not
    // depend on the per-process hash seed (tests/loading.rs
    // repeated_processes_produce_byte_identical_outputs).
    /// Per loaded package, every label its non-macro rules name as an
    /// input (Package.java:893-920's assumed input files), built on the
    /// first source-file lookup in the package. Loaded packages never
    /// change, so the index never goes stale (lookups only; no order).
    declared_inputs: Shared<HashMap<PackageId, HashSet<Label>>>,
    /// Source-file targets already resolved: label -> path. A pure memo of
    /// [`Self::target`]; its filesystem side effects are recorded once
    /// (lookups only).
    source_targets: Shared<crate::fast_hash::FxHashMap<Label, PathBuf>>,
    /// Rule targets already resolved, by the label's hash: a pure memo of
    /// [`Self::target`] (loaded packages never change), whose entry serves
    /// a label equal to its rule's (a hash collision takes the lookup).
    rule_targets: Shared<crate::fast_hash::FxHashMap<u64, Arc<Rule>>>,
    /// Source-file targets analyzed: their analysis (the target and its
    /// visibility's package groups) does not depend on the configuration or
    /// the consumer, so it runs once per label (a ConfiguredTargetKey of an
    /// input file has no configuration), not once per dependency edge
    /// (lookups only).
    analyzed_sources: Shared<crate::fast_hash::FxHashSet<Label>>,
    /// Top-level functions of every loaded package (Args `map_each`,
    /// crate::analysis_runtime::LoadedFunctions).
    loaded_functions: Arc<crate::analysis_runtime::LoadedFunctions>,
    /// The targets whose `Target.actions` views the analysis keeps
    /// (crate::target_actions): the attribute dependencies of the requested
    /// analysis-test rules, decided before the analysis
    /// ([`Engine::inspected_targets`]).
    inspected_targets: Arc<InspectedTargets>,
    generated: Shared<BTreeMap<Label, (Label, String)>>,
    group_nodes: Shared<BTreeMap<Label, Arc<GroupNode>>>,
    group_budget: GroupBudget,
    /// The configurations of the build: requested targets are analyzed in
    /// the top-level one; dependency edges keep their parent's configuration
    /// except across the exec transition and Starlark rule/attribute
    /// transitions (docs/CONFIGURATION.md).
    configurations: Configurations,
    /// Declared source files that do not exist (path -> label).
    missing_sources: Shared<BTreeMap<PathBuf, Label>>,
    /// Warnings in emission order, without Bazel's `WARNING: ` prefix (added
    /// by the CLI): filtered target patterns and analysis warnings.
    warnings: Vec<String>,
    /// PlatformValue per platform label and configuration
    /// (PlatformFunction, analysis/platform/PlatformFunction.java:57-126).
    platforms: Shared<BTreeMap<ConfiguredTargetKey, Result<Arc<PlatformInfo>, PlatformError>>>,
    /// Platforms being resolved (reentrancy guard).
    resolving_platforms: Vec<ConfiguredTargetKey>,
    /// The modules' `register_execution_platforms` patterns with the
    /// repository each is parsed in (crate::repository::RepositorySet::
    /// execution_platform_registrations), once per build.
    module_execution_platforms: Option<Result<Vec<(String, String)>, String>>,
    /// Rules analyzed while resolving a platform (no toolchain context).
    empty_configuration_rules: Shared<BTreeSet<ConfiguredTargetKey>>,
    /// RegisteredToolchainsValue per configuration, computed when a rule
    /// first requests a toolchain type
    /// (skyframe/toolchains/RegisteredToolchainsFunction.java:64-147).
    registered_toolchains: BTreeMap<ConfigId, Result<Arc<RegisteredToolchains>, ResolutionError>>,
    /// Reentrancy guards of [`Self::registered_toolchains`]: per
    /// configuration whose registered toolchains are being computed, the
    /// registered toolchain target being analyzed (a stack: an exec edge of
    /// a registered target may compute another configuration's).
    computing_toolchains: Vec<ConfiguredTargetKey>,
    /// Present only during the separate configured-root cquery invocation.
    root_checkpoint: Option<root_checkpoint::Request>,
    /// The cycle report of a registered toolchain that needs toolchain
    /// resolution itself (Self::toolchain_cycle), per configuration.
    toolchain_cycle_reports: BTreeMap<ConfigId, String>,
    /// RegisteredExecutionPlatformsValue per configuration with
    /// `--extra_execution_platforms` (the platforms in registration order,
    /// before the host platform; RegisteredExecutionPlatformsFunction.java:72-157),
    /// computed when a rule of the configuration first resolves toolchains.
    registered_execution_platforms: BTreeMap<ConfigId, Result<ExecutionPlatforms, ResolutionError>>,
    /// Reentrancy guards of [`Self::registered_execution_platforms`]: per
    /// configuration whose execution platforms are being computed, the
    /// registered target being analyzed.
    computing_execution_platforms: Vec<ConfiguredTargetKey>,
    /// The cycle report of a registered execution platform that needs
    /// toolchain resolution itself (Self::execution_platform_cycle), per
    /// configuration.
    execution_platform_cycle_reports: BTreeMap<ConfigId, String>,
    /// The exec configuration of each analyzed target's default exec group
    /// (its parent configuration when the exec transition is a no-op), for
    /// targets with exec-transition dependency edges.
    exec_configurations: Shared<KeyMap<ConfigId>>,
    /// Whether a Starlark flag's rule explicitly sets `scope = "target"`
    /// (reset by the exec transition), per flag (computed on first use).
    flag_scopes: Shared<BTreeMap<Label, bool>>,
    /// The interned exec configuration of each (parent configuration,
    /// execution platform) (Self::exec_configuration): the exec transition
    /// is a function of the parent's interned configuration (never replaced
    /// once interned), the platform and the parent's target-scoped flags
    /// (Self::target_scoped_flags: the Starlark flag labels of the
    /// top-level and the parent configuration, and their `flag_scopes`
    /// entries, fixed once recorded), so it is computed once per pair.
    /// Only successes are memoized; cleared with `configurations` and
    /// `flag_scopes` (Self::set_configuration).
    exec_transitions: Shared<HashMap<(ConfigId, Label), ConfigId>>,
    /// Applied Starlark transitions: the resulting configuration
    /// (StarlarkTransitionCache; failures are not cached).
    transition_cache: Shared<BTreeMap<TransitionCacheKey, (TransitionConfigurations, Vec<String>)>>,
    /// StarlarkBuildSettingsDetailsValue per referenced setting label.
    transition_details: Shared<BTreeMap<Vec<Label>, Result<TransitionDetails, String>>>,
    /// The configuration of each Starlark-transition attribute of each
    /// analyzed target (read by the build loop).
    edge_configs: Shared<KeyMap<BTreeMap<String, TransitionConfigurations>>>,
    /// A target requested with a rule transition that changed its
    /// configuration delegates to the key it was analyzed under
    /// (RuleTransitionApplier, analysis/producers/RuleTransitionApplier.java:69-110,
    /// 340-378): requested key -> analyzed key.
    rule_delegations: Shared<BTreeMap<ConfiguredTargetKey, ConfiguredTargetKey>>,
    /// The requested top-level rule being analyzed when its rule is test
    /// trimmed (not alias-like): its top-level key precedes it in cycle paths
    /// (Self::cycle_error).
    requested_trimmed_root: Option<ConfiguredTargetKey>,
    /// The resolved toolchain context of each toolchain-resolving rule of
    /// the build (UnloadedToolchainContext), read by the build loop.
    toolchain_contexts: Shared<KeyMap<Arc<UnloadedToolchainContext>>>,
    /// The other exec groups of each toolchain-resolving rule's
    /// ToolchainCollection (docs/EXEC_GROUPS.md; the default `test` group of
    /// a Starlark test rule, docs/TEST_FLAGS.md).
    exec_group_contexts: Shared<KeyMap<crate::exec_groups::TargetExecGroups>>,
    /// The exec configuration of each named exec group with
    /// `config.exec(exec_group = NAME)` dependency edges.
    group_exec_configurations: Shared<BTreeMap<(ConfiguredTargetKey, String), ConfigId>>,
    /// The exec group, execution platform and exec properties of each
    /// planned Starlark action (docs/EXEC_GROUPS.md), by action id
    /// (lookups only, never iterated).
    action_executions: ActionExecutions,
    /// Phase-2 state of the current build (Self::plan_pending).
    action_planning: Option<ActionPlanning>,
    /// The build's plan while phase 2 walks it (Self::plan_targets): a
    /// phase-2 step that analyzes targets (a deferred target platform's
    /// tree, Self::deferred_target_platform) appends them to it, so that
    /// every configured node phase 1 can later find memoized is planned.
    planning_plan: Option<Plan>,
    /// P3 (docs/PARALLEL_ANALYSIS.md): the coordinator is preparing a
    /// target ahead of its turn (or checking whether it may); anything
    /// whose effect the turn order decides — analyzing a target, loading
    /// a package — aborts that work instead (Self::ahead_abort).
    ahead: bool,
    /// Incremental tracking: the labels a dependency view's miss path
    /// looked up, by view key, re-issued as accesses on every hit
    /// (Self::plan_dependency_view), so the accesses a consumer's frame
    /// records do not depend on who filled the memo (P3 review item 1).
    view_accesses: Shared<HashMap<ConfiguredTargetKey, Arc<[Label]>>>,
    /// The open captures of Engine::target lookups (innermost last).
    access_capture: Vec<Vec<Label>>,
    /// `BAZEL_RS_T3_VERIFY_ASPECT_ACCESSES`: the open captures of the
    /// tracker's aspect applications (Engine::track_aspect_application).
    aspect_capture: Vec<Vec<crate::aspects::AspectApplicationKey>>,
    /// The artifacts a dependency view's miss path registered, by view
    /// key: a memo hit registers them again, so a registration made by a
    /// target prepared ahead of its turn becomes visible where the
    /// sequential engine makes it (ArtifactIndex stamps; P3 review item 2).
    view_artifacts: Shared<HashMap<ConfiguredTargetKey, Artifacts>>,
    /// The work ahead of its turn hit such a step (sticky: a caller may
    /// swallow the error).
    ahead_aborted: bool,
    /// The analysis workers running rule implementations (P3), started by
    /// the first pipelined plan_targets of a build.
    analysis_pool: Option<parallel::AnalysisPool>,
    /// The lowering workers of deferred action lowering (P4,
    /// crate::engine::lowering), started with the analysis workers.
    lowering_pool: Option<lowering::LoweringPool>,
    /// Targets analyzed as toolchain implementations, with their parent's
    /// execution platform (the PlatformInfo label), which their own
    /// resolution forces (ToolchainContextUtil.java:136-141; docs/TOOLCHAINS.md).
    toolchain_implementations: Shared<BTreeMap<ConfiguredTargetKey, Label>>,
    /// Duplicate-label attribute errors of Starlark rules, reported with
    /// their other prerequisite errors (Self::starlark_prerequisite_errors).
    deferred_duplicates: Shared<crate::fast_hash::FxHashMap<ConfiguredTargetKey, Vec<String>>>,
    /// Source directories used as file targets (path -> label).
    /// Several labels (a directory and links to it, N28d) may name one.
    source_directories: Shared<BTreeMap<PathBuf, BTreeSet<Label>>>,
    /// `source_target`'s probes of the directories on a source path.
    source_dir_probes: Shared<SourceProbeMap>,
    /// `source_target`'s symlinked sources ([`SourceLookup`]).
    linked_sources: Shared<HashMap<Label, SourceLookup>>,
    /// Request-only policy; tree/manifest/mode flags live in configurations.
    compact_repo_mapping: bool,
    /// A label `--run_under` (LabelRunUnder): the late-bound
    /// `:run_under_exec_config`/`:run_under_target_config` edge of every
    /// test rule in a target configuration ([`RunUnderEdge`]).
    run_under: Option<RunUnderEdge>,
    /// The requested top-level output groups of builds
    /// (`--output_groups`/`--run_validations`, N56,
    /// crate::output_group_info::determine_output_groups).
    output_selection: OutputSelection,
    /// Every aspect definition the invocation can reach (N58,
    /// crate::aspects): exported by loaded `.bzl` modules, or the native
    /// ValidateTarget. Keyed by identity (`//pkg:def.bzl%name`).
    aspects: crate::aspects::AspectRegistry,
    /// The aspects requested by `--aspects`, as identities, with
    /// `--experimental_use_validation_aspect`'s ValidateTarget appended
    /// (BuildRequest.getAspects, BuildRequest.java:421-427).
    requested_aspects: Vec<String>,
    /// `--aspects_parameters` values (AspectParameters).
    aspect_parameters: BTreeMap<String, String>,
    /// The select()-configured custom rules produced by phase 1, shared with
    /// the plan. Both aspect dependency analysis and implementation planning
    /// must walk these same resolved attributes, regardless of pending flushes.
    configured_rules: Shared<crate::fast_hash::FxHashMap<ConfiguredTargetKey, Arc<Rule>>>,
    /// The configuration of each label attribute of each aspect
    /// application (base configured target key, aspect identity), computed
    /// when phase 1 analyzes the application's own attribute dependencies
    /// (Self::aspect_attribute_configurations) and read by its planning.
    aspect_attribute_configs: Shared<AspectAttributeConfigs>,
    /// The `propagation_predicate` result per (target label, aspect
    /// descriptor) (it reads the label, rule class and tags only) and the
    /// function `attr_aspects`/`toolchains_aspects` lists per (configured
    /// target, descriptor):
    /// evaluated once, print()ing once (crate::aspect_propagation).
    aspect_predicates: Shared<BTreeMap<(Label, String), bool>>,
    #[allow(clippy::type_complexity)]
    aspect_attr_aspects: Shared<
        BTreeMap<(ConfiguredTargetKey, String), (Option<Arc<[String]>>, Option<Arc<[String]>>)>,
    >,
    /// The aspect's own toolchain contexts per (configuration, aspect
    /// identity) (Self::aspect_toolchain_contexts), resolved by phase 1
    /// and read by the application's planning.
    aspect_toolchains: Shared<BTreeMap<(ConfigId, String), Arc<AspectToolchains>>>,
    /// Set while an aspect's toolchain context is resolved: its
    /// ToolchainException is reported as is (AspectFunction's
    /// AspectCreationException), not as a target's `While resolving
    /// toolchains for target` error (Self::toolchain_error).
    resolving_aspect_toolchains: bool,
    /// Whether the building command runs tests (BuildRequest.shouldRunTests
    /// keeps the `default` group for failure reporting).
    tests_requested: bool,
    /// The last planned build's reported output groups (label, group,
    /// range of its `requested` artifacts), for the build event plan.
    bep_groups: Vec<(Label, String, usize, usize)>,
    /// The target of a `run` build and what it runs (Self::build_for_run).
    run_requests: BTreeSet<Label>,
    /// Whether the run requests need their runfiles tree (`run`), or only
    /// the runfiles artifacts (`test` stages them itself).
    run_trees: bool,
    run_plans: BTreeMap<Label, RunPlan>,
    /// Record what a later request of a subset of these targets reuses
    /// (crate::snapshot::derive): set while the analysis snapshot saves.
    derive_recording: bool,
    /// The last planned build's derivation roots (crate::snapshot::derive).
    derive_roots: Option<DeriveRoots>,
    /// The ids of the actions whose planning evaluated a build-info
    /// translation callback in the current build (snapshot blockers when
    /// the plan keeps them, Self::plan_request).
    build_info_actions: BTreeSet<String>,
    /// Errors reported during a build that do not fail it, without the
    /// `ERROR: ` prefix (runfiles prefix conflicts under ConflictPolicy.ERROR).
    errors: Vec<String>,
    /// `--workspace_status_command`/`--embed_label` of later builds
    /// (WorkspaceStatusAction.Options; N63).
    workspace_status: crate::workspace_status::WorkspaceStatusOptions,
    /// The one computed workspace status of this invocation (N63
    /// follow-up): computed exactly once, behind a OnceLock so parallel
    /// planning (N62) can never run the status script twice.
    workspace_status_once: std::sync::OnceLock<crate::workspace_status::ComputedWorkspaceStatus>,
    /// Whether this invocation executes (--nobuild stops before the
    /// execution phase, BuildRequestOptions.performExecutionPhase
    /// :154-160; the workspace status action is an execution-phase
    /// artifact, so it is not planned under --nobuild).
    execute_build: bool,
    /// A `--nobuild` planning saved for derived executing builds
    /// (`bazel-rs affected`'s head, crate::affected::SAVE_VAR) traversed
    /// every source directory an executing build of its plan would, and
    /// none failed: its source-directory actions may serve such a build
    /// (crate::snapshot::derive::Coverage::source_directories_checked).
    source_directories_checked: bool,
    /// `--keep_going`/`-k` (KeepGoingOption, docs/KEEP_GOING.md): loading
    /// and analysis failures skip the targets they fail instead of failing
    /// the build.
    keep_going: bool,
    /// The keep-going bookkeeping of the current build ([`keep_going::State`]).
    keep_going_state: keep_going::State,
    /// The keep-going outcome of the last planned build, taken by
    /// [`Self::plan_request`].
    keep_going_plan: Option<crate::request::KeepGoingPlan>,
    /// None for the label-only API: supplied labels are explicit. CLI pattern
    /// requests record positive SINGLE_TARGET provenance before expansion.
    explicit_targets: Option<BTreeSet<Label>>,
    skip_incompatible_explicit_targets: bool,
    skipped_incompatible: BTreeSet<Label>,
    incompatible_errors: BTreeMap<Label, String>,
    /// While a keep-going target pattern phase expands a wildcard: the
    /// loading errors of its packages, each skipped (`Some`), instead of
    /// failing the pattern (`None`).
    pattern_load_errors: Option<Vec<String>>,
    /// The packages of the wildcard being expanded that failed to load at
    /// all (a package whose BUILD file does not compile is a package with
    /// errors, not missing): every one of them missing, the keep-going
    /// expansion found no target (B110).
    pattern_missing_packages: usize,
    /// The pattern whose parsing (`true`) or expansion failed a target
    /// pattern phase without `--keep_going` (its `Skipping 'P': …`,
    /// crate::failure_console).
    failed_pattern: Option<(String, bool)>,
    /// The labels the last analysis requested (a failed `cquery`'s `Analysis
    /// of target 'L' failed; build aborted`, crate::failure_console).
    analysis_requested: Vec<Label>,
    /// The requested label whose analysis failed (without `--keep_going`):
    /// the one phase 1 was analyzing, or whose plan entries hold phase 2's
    /// failing target (B106: the abort message's and the build events'
    /// failed target, crate::failure_console).
    analysis_failed_root: Option<Label>,
    /// The plan's length as each requested label's phase 1 began (its plan
    /// entries follow: [`Self::analysis_failed_root`] of a phase 2 failure).
    root_plan_offsets: Vec<usize>,
    /// The last planning failed on missing (or unreadable) action inputs: an
    /// execution failure Bazel reports when the action runs
    /// (crate::failure_console); the requested targets it fails.
    input_failure: Option<Vec<Label>>,
    /// `query`: a package whose BUILD file fails part-way loads with the
    /// targets it declared before the failure (a package with errors,
    /// Package.containsErrors) instead of failing (crate::engine::query).
    pub(crate) keep_packages_in_error: bool,
    /// The packages loaded with errors and their failures.
    pub(crate) packages_in_error: HashMap<PackageId, String>,
    /// Their failures not reported yet (the query's error events).
    pub(crate) package_error_events: Vec<String>,
    /// Dependency tracking for incremental analysis (crate::engine's
    /// `incremental` module), on while the analysis snapshot saves.
    incremental: Option<Box<incremental::Tracker>>,
    /// BAZEL_RS_EVAL_VERIFY_PHASE1: the configured targets phase 2
    /// analyzed (a deferred target platform's tree) into the plan.
    phase2_analyzed: BTreeSet<ConfiguredTargetKey>,
    /// The analysis mode forced on this engine (BAZEL_RS_EVAL_VERIFY's
    /// two engines); `None`: `BAZEL_RS_ANALYSIS` decides.
    eval_mode: Option<eval::AnalysisMode>,
    /// Inside BAZEL_RS_EVAL_VERIFY's comparison (no nested verification),
    /// with what the comparison reads of phase 1 (eval::verify).
    eval_verifying: Option<Box<eval::verify::Observed>>,
    /// BAZEL_RS_ANALYSIS=eval (S2, the CsMatch split): the error the next
    /// flush (`plan_pending`) fails with: the walk re-analyzing the chain
    /// of a flush that failed in the tape, for the walk's error text.
    eval_flush_failure: Option<String>,
    /// BAZEL_RS_ANALYSIS=eval (S3, pass 2): the deferred flushes' tape
    /// effects a walk applies at their plan positions
    /// (eval::linearize::pass2).
    eval_pass2: Option<Box<eval::linearize::pass2::Pending>>,
    /// BAZEL_RS_ANALYSIS=eval (S3): this build's phase 2 runs after phase 1
    /// (flushes deferred): its walks prepare on the workers
    /// (parallel::frozen).
    eval_async_phase2: bool,
    /// S3: the frozen view of the walk running (parallel::frozen): the
    /// planning state's `views`, `target_identities` and
    /// `native_output_groups` are in it meanwhile.
    frozen_walk: Option<Arc<parallel::Frozen>>,
    /// Task D: the frozen walk's jobs started during phase 1 over the
    /// flushed plan segments (parallel::buffer::EarlyCt2), handed to the
    /// first buffered walk.
    early_ct2: Option<Box<parallel::EarlyCt2>>,
}

impl Engine {
    pub fn new(root: PathBuf) -> Self {
        Self::with_repositories(Arc::new(RepositorySet::new(root)))
    }

    pub fn with_repositories(repositories: Arc<RepositorySet>) -> Self {
        Self {
            repositories,
            packages: Default::default(),
            emitted_bzl_prints: Default::default(),
            loading_phase_threads: std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1),
            analyze_depth: 0,
            prefetch: None,
            prefetch_followed: HashSet::new(),
            prefetch_platforms: None,
            skip_teardown: false,
            cquery_capture: None,
            cquery_files: false,
            cquery_build: false,
            cquery_transitions: false,
            cquery_fragments: false,
            aquery_capture: None,
            console_owners: Default::default(),
            streamed_redo: None,
            abandon_analysis_workers: false,
            declared_inputs: Default::default(),
            source_targets: Default::default(),
            rule_targets: Default::default(),
            analyzed_sources: Default::default(),
            loaded_functions: Arc::default(),
            inspected_targets: Arc::default(),
            generated: Default::default(),
            group_nodes: Default::default(),
            group_budget: GroupBudget::default(),
            configurations: Configurations::default(),
            missing_sources: Default::default(),
            warnings: Vec::new(),
            platforms: Default::default(),
            resolving_platforms: Vec::new(),
            module_execution_platforms: None,
            empty_configuration_rules: Default::default(),
            registered_toolchains: BTreeMap::new(),
            computing_toolchains: Vec::new(),
            root_checkpoint: None,
            toolchain_cycle_reports: BTreeMap::new(),
            registered_execution_platforms: BTreeMap::new(),
            computing_execution_platforms: Vec::new(),
            execution_platform_cycle_reports: BTreeMap::new(),
            exec_configurations: Default::default(),
            flag_scopes: Default::default(),
            exec_transitions: Default::default(),
            transition_cache: Default::default(),
            transition_details: Default::default(),
            edge_configs: Default::default(),
            rule_delegations: Default::default(),
            requested_trimmed_root: None,
            toolchain_contexts: Default::default(),
            exec_group_contexts: Default::default(),
            group_exec_configurations: Default::default(),
            action_executions: Default::default(),
            action_planning: None,
            planning_plan: None,
            ahead: false,
            view_accesses: Default::default(),
            access_capture: Vec::new(),
            aspect_capture: Vec::new(),
            view_artifacts: Default::default(),
            ahead_aborted: false,
            analysis_pool: None,
            lowering_pool: None,
            toolchain_implementations: Default::default(),
            deferred_duplicates: Default::default(),
            source_directories: Default::default(),
            source_dir_probes: Default::default(),
            linked_sources: Default::default(),
            compact_repo_mapping: true,
            run_under: None,
            output_selection: OutputSelection::default(),
            aspects: crate::aspects::AspectRegistry::default(),
            requested_aspects: Vec::new(),
            aspect_parameters: BTreeMap::new(),
            configured_rules: Default::default(),
            aspect_attribute_configs: Default::default(),
            aspect_predicates: Default::default(),
            aspect_attr_aspects: Default::default(),
            aspect_toolchains: Default::default(),
            resolving_aspect_toolchains: false,
            tests_requested: false,
            bep_groups: Vec::new(),
            run_requests: BTreeSet::new(),
            run_trees: true,
            derive_recording: false,
            derive_roots: None,
            run_plans: BTreeMap::new(),
            build_info_actions: BTreeSet::new(),
            errors: Vec::new(),
            workspace_status: crate::workspace_status::WorkspaceStatusOptions::default(),
            workspace_status_once: std::sync::OnceLock::new(),
            execute_build: true,
            source_directories_checked: false,
            keep_going: false,
            keep_going_state: keep_going::State::default(),
            keep_going_plan: None,
            explicit_targets: None,
            skip_incompatible_explicit_targets: false,
            skipped_incompatible: BTreeSet::new(),
            incompatible_errors: BTreeMap::new(),
            pattern_load_errors: None,
            pattern_missing_packages: 0,
            failed_pattern: None,
            analysis_requested: Vec::new(),
            analysis_failed_root: None,
            root_plan_offsets: Vec::new(),
            input_failure: None,
            keep_packages_in_error: false,
            packages_in_error: HashMap::new(),
            package_error_events: Vec::new(),
            incremental: None,
            phase2_analyzed: BTreeSet::new(),
            eval_mode: None,
            eval_verifying: None,
            eval_flush_failure: None,
            eval_pass2: None,
            eval_async_phase2: false,
            frozen_walk: None,
            early_ct2: None,
        }
    }

    /// A label-typed command-line option, converted with the main
    /// repository mapping (CoreOptionConverters.convertOptionsLabel,
    /// options/CoreOptionConverters.java:351-357).
    pub fn parse_option_label(&self, text: &str) -> Result<Label, String> {
        self.repositories.parse(text, "", "")
    }

    /// A label `--run_under` of later builds: `label` in the test exec
    /// group's exec configuration (`exec`, the default
    /// `--incompatible_bazel_test_exec_run_under`) or the target's.
    pub fn set_run_under(&mut self, label: Label, exec: bool) {
        self.run_under = Some(RunUnderEdge { label, exec });
    }

    /// The analysis dependency key of the run_under edge of a test rule
    /// configured in `config` (BaseRuleClasses.RUN_UNDER_EXEC_CONFIG /
    /// RUN_UNDER_TARGET_CONFIG: null in an exec configuration).
    fn run_under_dependency_key(
        &self,
        config: ConfigId,
    ) -> Option<Arc<analysis::RunUnderPrerequisite>> {
        let run_under = self.run_under.as_ref()?;
        if self.configurations.get(config).native.is_exec {
            return None;
        }
        let label = run_under.label.to_string();
        Some(Arc::new(analysis::RunUnderPrerequisite {
            key: analysis::dependency_key(&label, self.run_under_exec_edge(run_under)),
            label,
        }))
    }

    /// Whether the run_under edge uses the `test` exec group's exec
    /// transition: `--incompatible_bazel_test_exec_run_under` in the
    /// built-in profile (where `@bazel_tools` and the default `test` exec
    /// group exist, D3 of docs/TEST_FLAGS.md); the explicit-module profile
    /// configures the runner in the target configuration.
    fn run_under_exec_edge(&self, run_under: &RunUnderEdge) -> bool {
        run_under.exec && self.repositories.root("bazel_tools").is_ok()
    }

    /// Request-only mapping compression; other runfiles flags are configured.
    pub fn set_compact_repo_mapping(&mut self, compact: bool) {
        self.compact_repo_mapping = compact;
    }

    /// Configuration-sensitive policy, never the first-pass CLI view. The
    /// retained request view supplies only compact repo mapping policy.
    fn configured_runfiles_options(
        &self,
        config: ConfigId,
    ) -> crate::runfiles_tree::RunfilesOptions {
        crate::runfiles_tree::RunfilesOptions {
            compact_repo_mapping: self.compact_repo_mapping,
            ..Default::default()
        }
        .configured(&self.configurations.get(config).native)
    }

    /// The workspace status options of later builds
    /// (`--workspace_status_command`, `--embed_label`;
    /// WorkspaceStatusAction.Options, N63).
    pub fn set_workspace_status(
        &mut self,
        options: crate::workspace_status::WorkspaceStatusOptions,
    ) {
        self.workspace_status = options;
    }

    /// Whether later builds execute their actions (`--nobuild` stops
    /// before the execution phase: BuildRequestOptions
    /// .performExecutionPhase :154-160, ExecutionTool.executeBuild
    /// :364-366). Under --nobuild the workspace status action is not
    /// planned: it is an execution-phase artifact (BuildView adds it to
    /// artifactsToBuild only on the execution path).
    pub fn set_execute_build(&mut self, execute: bool) {
        self.execute_build = execute;
    }

    /// Whether the configured-query graph records important output files
    /// (`cquery --output=files`, keyed separately: crate::cquery_state).
    pub fn set_cquery_build(&mut self, build: bool) {
        self.cquery_build = build;
    }

    pub fn set_cquery_transitions(&mut self, transitions: bool) {
        self.cquery_transitions = transitions;
    }

    pub fn set_cquery_fragments(&mut self, fragments: bool) {
        self.cquery_fragments = fragments;
    }

    pub fn set_cquery_files(&mut self, files: bool) {
        self.cquery_files = files;
    }

    /// `--keep_going` (docs/KEEP_GOING.md): later target pattern phases skip
    /// the patterns and packages that fail to load, later builds the
    /// targets whose analysis fails.
    pub fn set_keep_going(&mut self, keep_going: bool) {
        self.keep_going = keep_going;
    }

    pub fn set_skip_incompatible_explicit_targets(&mut self, skip: bool) {
        self.skip_incompatible_explicit_targets = skip;
    }

    /// Whether later builds execute (see `set_execute_build`).
    pub fn execute_build(&self) -> bool {
        self.execute_build
    }

    /// W7: the process exits when this command ends (the CLI, never a
    /// library user that keeps building): a `--nobuild` build leaves its
    /// analysis and planning maps to the OS instead of tearing them down.
    pub fn set_skip_teardown(&mut self, skip: bool) {
        self.skip_teardown = skip;
    }

    /// Whether this engine is left to the OS when its command ends (W7,
    /// [`Self::set_skip_teardown`]): a `--nobuild` build of the CLI, whose
    /// planning maps were forgotten at the end of planning. The CLI then
    /// never drops the engine either; an executing build's engine is freed
    /// while the build executes (L2-W4).
    pub fn skips_teardown(&self) -> bool {
        self.skip_teardown && !self.execute_build
    }

    /// The one workspace status computation of this invocation (N63
    /// follow-up): OnceLock-guarded so it runs exactly once even when
    /// parallel planning (N62) reaches it from several threads.
    fn workspace_status_computed(
        &self,
        client_env: &BTreeMap<String, std::ffi::OsString>,
    ) -> &crate::workspace_status::ComputedWorkspaceStatus {
        self.workspace_status_once.get_or_init(|| {
            // A speculative phase 2 (eval::nodes::speculate) never runs the
            // status command: it fails, and the sequential pass flushes.
            if eval::nodes::speculate::speculating() {
                return crate::workspace_status::ComputedWorkspaceStatus::Failed(
                    crate::workspace_status::WorkspaceStatusError(
                        "the workspace status is not computed by a speculative phase 2".to_owned(),
                    ),
                );
            }
            match crate::workspace_status::compute(
                &self.workspace_status,
                self.repositories.main_root(),
                client_env,
                crate::workspace_status::current_time_millis(client_env),
            ) {
                Ok(status) => crate::workspace_status::ComputedWorkspaceStatus::Ok(status),
                Err(error) => crate::workspace_status::ComputedWorkspaceStatus::Failed(error),
            }
        })
    }

    /// The requested top-level output groups of later builds
    /// (`--output_groups` tokens with their `+`/`-` prefixes and
    /// `--run_validations`), BuildRequest.getTopLevelArtifactContext's
    /// output-group half.
    pub fn set_output_selection(&mut self, selection: OutputSelection) {
        self.output_selection = selection;
    }

    /// Record what a later request of a subset of this build's targets
    /// reuses (crate::snapshot::derive), for the analysis snapshot's save.
    pub fn set_derive_recording(&mut self, on: bool) {
        self.derive_recording = on;
    }

    /// Whether the building command also runs the tests it builds
    /// (BuildRequest.shouldRunTests: `bazel test`).
    pub fn set_tests_requested(&mut self, tests: bool) {
        self.tests_requested = tests;
    }

    /// The effective top-level output groups of a build
    /// (OutputGroupInfo.determineOutputGroups over `--output_groups`,
    /// `--run_validations`, `--experimental_use_validation_aspect` and the
    /// command).
    fn selected_output_groups(&self) -> BTreeSet<String> {
        crate::output_group_info::determine_output_groups(
            &self.output_selection.groups,
            self.output_selection.run_validations,
            self.output_selection.use_validation_aspect,
            self.tests_requested,
        )
    }

    /// The top-level aspects of builds (BuildRequest.getAspects,
    /// BuildRequest.java:421-427): the `--aspects` list, plus the native
    /// ValidateTarget when validation actions run through the aspect
    /// (`--experimental_use_validation_aspect`, ValidationMode.ASPECT) and
    /// it was not already requested.
    pub fn set_requested_aspects(
        &mut self,
        aspects: Vec<String>,
        parameters: BTreeMap<String, String>,
    ) {
        self.requested_aspects = aspects;
        self.aspect_parameters = parameters;
    }

    /// `--experimental_use_validation_aspect` (ValidationMode.ASPECT).
    pub fn set_use_validation_aspect(&mut self, enabled: bool) {
        self.output_selection.use_validation_aspect = enabled;
    }

    /// The effective top-level aspect identities, ValidateTarget appended
    /// when the validation aspect mode is on.
    fn effective_aspects(&self) -> Vec<String> {
        let mut aspects = self.requested_aspects.clone();
        if self.output_selection.run_validations
            && self.output_selection.use_validation_aspect
            && !aspects
                .iter()
                .any(|aspect| aspect == crate::aspects::VALIDATION_ASPECT_IDENTITY)
        {
            aspects.push(crate::aspects::VALIDATION_ASPECT_IDENTITY.to_owned());
        }
        aspects
    }

    /// The aspects of an `attr.*(aspects = [...])` list of `rule`, loaded,
    /// each with the parameters `rule` gives it
    /// (crate::aspects::AspectDefinition::for_attribute_of).
    fn attribute_aspects(
        &mut self,
        rule: &Rule,
        identities: &[String],
    ) -> Result<Vec<std::sync::Arc<crate::aspects::AspectDefinition>>, String> {
        let mut aspects = Vec::with_capacity(identities.len());
        for identity in identities {
            let definition = self
                .aspect_definition(identity, true)?
                .ok_or_else(|| format!("Aspect '{identity}' is unknown"))?;
            aspects.push(match definition.for_attribute_of(rule) {
                Some(parameterized) => std::sync::Arc::new(parameterized),
                None => definition,
            });
        }
        Ok(aspects)
    }

    /// [`Self::attribute_aspects`] over the definitions loaded already (an
    /// unloaded one is skipped, as the registry lookup always did).
    fn loaded_attribute_aspects(
        &self,
        rule: &Rule,
        identities: &[String],
    ) -> Vec<std::sync::Arc<crate::aspects::AspectDefinition>> {
        identities
            .iter()
            .filter_map(|identity| self.aspects.get(identity))
            .map(|definition| match definition.for_attribute_of(rule) {
                Some(parameterized) => std::sync::Arc::new(parameterized),
                None => definition,
            })
            .collect()
    }

    /// The top-level aspects as LoadAspectsFunction.getTopLevelAspects
    /// builds them (skyframe/LoadAspectsFunction.java:82-126): an
    /// AspectsList over the `--aspects` classes in order, each Starlark
    /// aspect preceded by its required aspects (AspectsList.Builder,
    /// required first, each aspect once; a repeated explicit aspect fails),
    /// a native class put once.
    fn top_level_aspects_list(
        &mut self,
    ) -> Result<Vec<std::sync::Arc<crate::aspects::AspectDefinition>>, String> {
        let _shared = incremental::SharedScope::enter("top_level_aspects_list");
        let mut list = crate::rule_declarations::AspectsListBuilder::default();
        for identity in self.effective_aspects() {
            if identity == crate::aspects::VALIDATION_ASPECT_IDENTITY {
                // Builder.addAspect(NativeAspectClass): a plain put.
                if !list.contains(&identity) {
                    list.add(&identity, None)
                        .map_err(|error| error.to_string())?;
                }
                continue;
            }
            self.add_top_level_aspect(&mut list, &identity, None, 0)?;
        }
        let mut definitions = Vec::new();
        for identity in list.build() {
            let definition = self
                .aspect_definition(&identity, true)?
                .ok_or_else(|| format!("Aspect '{identity}' is unknown"))?;
            if identity == crate::aspects::VALIDATION_ASPECT_IDENTITY {
                // Native aspects ignore top-level parameters
                // (NativeAspectDetails.getTopLevelAspect).
                definitions.push(definition);
                continue;
            }
            // AspectsList.buildAspects: each Starlark aspect with its
            // top-level parameters (StarlarkDefinedAspect.
            // extractTopLevelParameters, :345-390).
            let mut top_level = (*definition).clone();
            top_level.parameters = self.top_level_aspect_parameters(&definition)?;
            top_level.top_level = true;
            top_level.refresh_descriptor();
            definitions.push(std::sync::Arc::new(top_level));
        }
        Ok(definitions)
    }

    /// The `--aspects_parameters` values of `aspect`'s parameter attributes
    /// (public, of a scalar or string-list type), typed by their attribute
    /// (StarlarkDefinedAspect.extractTopLevelParameters: boolean, int and
    /// string parsing, :345-416).
    fn top_level_aspect_parameters(
        &self,
        aspect: &crate::aspects::AspectDefinition,
    ) -> Result<BTreeMap<String, crate::custom_rule::AttrValue>, String> {
        use crate::custom_rule::{AttrKind, AttrValue};
        let mut parameters = BTreeMap::new();
        for (parameter, raw) in &self.aspect_parameters {
            let Some((_, spec)) = aspect.declaration.attrs.iter().find(|(attr, spec)| {
                attr == parameter && crate::aspects::is_parameter_attribute(attr, spec)
            }) else {
                continue;
            };
            let value = match spec.kind {
                AttrKind::Bool => match raw.to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "t" | "y" => AttrValue::Bool(true),
                    "false" | "0" | "no" | "f" | "n" => AttrValue::Bool(false),
                    _ => {
                        return Err(format!(
                            "{}: expected value of type 'bool' for attribute '{parameter}' but got '{raw}'",
                            aspect.identity
                        ));
                    }
                },
                AttrKind::Int => AttrValue::Int(raw.parse().map_err(|_| {
                    format!(
                        "{}: expected value of type 'int' for attribute '{parameter}' but got '{raw}'",
                        aspect.identity
                    )
                })?),
                AttrKind::StringList => {
                    AttrValue::Strings(raw.split(',').map(str::to_owned).collect::<Vec<_>>())
                }
                _ => AttrValue::String(raw.clone()),
            };
            parameters.insert(parameter.clone(), value);
        }
        Ok(parameters)
    }

    /// AspectsList.Builder.addAspect(StarlarkAspect, requiredByAspect)
    /// over a loaded definition: its `requires` first (recursively), then
    /// the aspect itself. A `--aspects` class loads public-only like a
    /// load(); a required aspect is the value the requiring aspect holds.
    fn add_top_level_aspect(
        &mut self,
        list: &mut crate::rule_declarations::AspectsListBuilder,
        identity: &str,
        required_by: Option<&str>,
        depth: usize,
    ) -> Result<(), String> {
        let definition = self
            .aspect_definition(identity, required_by.is_some())?
            .ok_or_else(|| format!("Aspect '{identity}' is unknown"))?;
        if depth < 256 {
            for required in &definition.declaration.requires {
                self.add_top_level_aspect(list, required, Some(identity), depth + 1)?;
            }
        }
        list.add(identity, required_by)
            .map_err(|error| error.to_string())
    }

    /// The aspect definition of `identity`, loading its `.bzl` export on
    /// first use (LoadAspectsFunction/AspectFunction.loadAspectFromBzl).
    /// `None` resolves nothing (an unknown identity is the caller's error).
    /// `allow_private` reads a private top-level binding: legal only for the
    /// attr(aspects=...) identities a rule class captured from its own
    /// `.bzl` (Bazel keeps the aspect value; it never re-resolves by load());
    /// top-level `--aspects` stay public-only like a load().
    fn aspect_definition(
        &mut self,
        identity: &str,
        allow_private: bool,
    ) -> Result<Option<std::sync::Arc<crate::aspects::AspectDefinition>>, String> {
        if let Some(definition) = self.aspects.get(identity) {
            return Ok(Some(definition));
        }
        let (loaded, prints) = load_aspect_definition(&self.repositories, identity, allow_private);
        self.emit_load_prints(prints);
        match loaded? {
            Some(definition) => {
                self.aspects.insert(definition);
                Ok(self.aspects.get(identity))
            }
            None => Ok(None),
        }
    }

    /// Analyze builds in `configuration` (default: the default configuration).
    /// `--loading_phase_threads` (LoadingPhaseThreadsOption.java: "auto"
    /// expands to the available processors; P2 of the parallel-analysis
    /// review). Must be positive.
    pub fn set_loading_phase_threads(&mut self, threads: usize) {
        self.loading_phase_threads = threads.max(1);
        self.repositories
            .enable_root_warming(self.loading_phase_threads);
    }

    /// `bazel coverage`'s computed `--instrumentation_filter` default
    /// (InstrumentationFilterSupport): the top-level configuration with the
    /// filter set, before analysis.
    pub fn set_instrumentation_filter(&mut self, filter: String) {
        let top = self.configurations.top_configuration();
        let mut native = top.native.clone();
        native.instrumentation.filter = Some(filter);
        let configuration = Configuration::new(native, top.starlark.clone());
        self.set_configuration(configuration);
    }

    /// B84: merge the top-level target platform's `flags`
    /// (`platform(flags = ...)`, crate::platform_flags) into the top-level
    /// configuration, as analysis starts (a no-op once merged).
    pub fn apply_top_platform_flags(&mut self) -> Result<(), String> {
        if let Some(configuration) = self.top_with_platform_flags()? {
            crate::config_registry::validate_top(&configuration)?;
            let raw = Arc::clone(self.configurations.top_configuration());
            self.set_configuration(configuration);
            self.configurations.set_raw_top(raw);
        }
        Ok(())
    }

    pub fn set_configuration(&mut self, configuration: Configuration) {
        self.configurations = Configurations::new(configuration);
        self.platforms.clear();
        self.registered_toolchains.clear();
        self.registered_execution_platforms.clear();
        self.flag_scopes.clear();
        self.exec_transitions.clear();
        self.transition_cache.clear();
        self.transition_details.clear();
    }

    /// Drain the warnings reported so far (also after a failed build, as
    /// Bazel prints warnings before the error that stops it).
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// Errors reported by a build that did not fail it (printed with
    /// Bazel's `ERROR: ` prefix by the CLI).
    pub fn take_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.errors)
    }

    /// The pattern whose parsing (`true`) or expansion failed the last
    /// target pattern phase without `--keep_going` (taken).
    pub fn take_failed_pattern(&mut self) -> Option<(String, bool)> {
        self.failed_pattern.take()
    }

    /// The labels the last analysis requested (taken).
    pub fn take_analysis_requested(&mut self) -> Vec<Label> {
        std::mem::take(&mut self.analysis_requested)
    }

    /// The requested label whose analysis failed, taken (None when unknown:
    /// a top-level aspect's failure, a failure before the requested
    /// targets' analysis).
    pub fn take_analysis_failed_root(&mut self) -> Option<Label> {
        self.analysis_failed_root.take()
    }

    /// Phase 2's failure `error` of the requested `labels`: the requested
    /// label whose phase 1 planned the failing target (its first plan entry:
    /// phase 1 plans a shared dependency in the first requested label's
    /// segment that reaches it). Phase 1's own failure was recorded where it
    /// happened.
    fn note_phase2_failure(&mut self, labels: &[Label], plan: &Plan, error: &str) {
        if self.keep_going || self.analysis_failed_root.is_some() {
            return;
        }
        let Some(failing) = crate::failure_console::events(error)
            .iter()
            .rev()
            .find_map(|event| crate::failure_console::failing_target(event))
            .map(str::to_owned)
        else {
            return;
        };
        let Some(position) = plan
            .iter()
            .position(|(key, _)| crate::rule_declarations::canonical_form(&key.label) == failing)
        else {
            return;
        };
        self.analysis_failed_root = self
            .root_plan_offsets
            .iter()
            .rposition(|offset| *offset <= position)
            .and_then(|root| labels.get(root))
            .cloned();
    }

    /// Whether the last planning failed on missing (or unreadable) action
    /// inputs (taken): the requested targets the failure fails (those whose
    /// requested or hidden artifacts are missing or built by an action that
    /// needs a failing one; genuine posts their failed TargetComplete, a
    /// test of theirs FAILED TO BUILD and the others NO STATUS).
    pub fn take_input_failure(&mut self) -> Option<Vec<Label>> {
        self.input_failure.take()
    }

    fn ignored(&self, repository: &str) -> Result<Arc<IgnoredSubdirectories>, String> {
        self.repositories.ignored_subdirectories(repository)
    }

    fn load_package(&mut self, package: &PackageId) -> Result<(), String> {
        // A label whose apparent repository the main repository does not see
        // (crate::label::unknown_repository_name) names no loadable package:
        // RepositoryMapping's unresolved name (cmdline/RepositoryName.java),
        // reported like PackageLookupFunction's repository error.
        if let Some(message) = crate::label::unresolvable_package_message(package) {
            return Err(message);
        }
        if !self.packages.contains_key(package) {
            if self.ahead {
                return Err(self.ahead_abort("package loading"));
            }
            let _span = crate::timeline::span("package", || {
                format!("@@{}//{}", package.repository, package.package)
            });
            // Phase-1 prefetch (crate::prefetch): a unit a background
            // worker loaded is committed here, at the sequential demand
            // point, exactly like an inline load; a sentinel unit re-runs
            // inline in `commit_load_unit` (P2).
            let prefetched = self
                .prefetch
                .as_ref()
                .and_then(|prefetch| prefetch.take(package));
            let inline = prefetched.as_ref().is_none_or(|unit| {
                unit.result
                    .as_ref()
                    .is_err_and(|error| crate::repository_demand::is_inline_rerun_sentinel(error))
            });
            let unit = match prefetched {
                Some(unit) => unit,
                None => self.load_package_attempt(package),
            };
            let result = self.commit_load_unit(package, unit);
            // An inline load may have prepared an extension group or
            // materialized a root a worker's unit was blocked on.
            if inline && let Some(prefetch) = &self.prefetch {
                let repositories = &self.repositories;
                prefetch.retry(|blocked| repositories.sentinel_ready(blocked));
            }
            return result;
        }
        Ok(())
    }

    /// Commit one finished load attempt at its commit slot (P2: the
    /// commit of a worker's result, in pattern order): the unit's
    /// buffered print lines are emitted — each not-yet-emitted `.bzl`
    /// module's in the package's load-DFS order, then the BUILD file's —
    /// and the package commits (validate_output_directory -> generated
    /// inserts -> packages.insert). On the no-demand sentinel (a worker,
    /// review §1.2) the `.bzl` lines are emitted now — those modules are
    /// cached and never evaluate again — the BUILD lines are dropped
    /// with the aborted evaluation, and the unit re-runs inline, where
    /// fetching is allowed, reproducing the sequential output: the fetch
    /// output lands exactly where the sequential load demanded the
    /// repository.
    fn commit_load_unit(
        &mut self,
        package: &PackageId,
        unit: package::LoadUnit,
    ) -> Result<(), String> {
        let repositories = Arc::clone(&self.repositories);
        let (steps, result) = settle_load_unit(&repositories, package, unit, || {
            load_package_attempt_in(&repositories, package)
        });
        let mut in_error = None;
        for step in steps {
            match step {
                LoadStep::Prints(prints) => self.emit_load_prints(prints),
                LoadStep::Committed(printed) => self.track_package_printed(package, printed),
                LoadStep::InError(partial) => in_error = Some(partial),
            }
        }
        match (result, in_error) {
            (Ok(rules), _) => self.commit_loaded_package(package, rules),
            // `query`: a package with errors loads with the targets it
            // declared before the failure (Package.containsErrors), the
            // failure an error event of the query (`package_error_events`).
            (Err(error), Some(partial)) if self.keep_packages_in_error => {
                self.commit_loaded_package(package, Arc::unwrap_or_clone(partial))?;
                self.packages_in_error
                    .insert(package.clone(), error.clone());
                self.package_error_events.push(error);
                Ok(())
            }
            (Err(error), _) => Err(error),
        }
    }

    /// Load the packages of one `//dir/...` pattern expansion (P2,
    /// review §3): with more than one package and thread, the loads run
    /// on a scoped pool of `--loading_phase_threads` workers — 16 MiB
    /// stacks (§1.6), each in no-demand mode with its own Starlark
    /// Module/heap/Evaluator, buffered prints and fresh thread-locals —
    /// and the coordinator commits in pattern (sequential) order, the
    /// first error in that order winning and later results discarded.
    /// A guard-aborted unit re-runs inline at its commit slot. With one
    /// thread (or one package) this is exactly the sequential P1 path.
    fn load_packages_parallel(
        &mut self,
        ids: &[PackageId],
        mut after_commit: impl FnMut(&mut Self, &PackageId) -> Result<(), String>,
    ) -> Result<(), String> {
        let pending: Vec<PackageId> = ids
            .iter()
            .filter(|id| !self.packages.contains_key(*id))
            .cloned()
            .collect();
        if pending.len() <= 1 || self.loading_phase_threads <= 1 {
            for id in ids {
                if let Err(error) = self.load_package(id) {
                    self.skip_package_error(load_failure(id, error))?;
                    continue;
                }
                after_commit(self, id)?;
            }
            return Ok(());
        }
        // Resolve the module graph on the coordinator before any worker
        // starts (review follow-up): resolution is coordinator-only work,
        // and a lazily-resolving worker could fetch outside the guard.
        // Already resolved, this is a cheap OnceLock read. So is the
        // repository store's path, whose first computation the analysis
        // snapshot records (W6R: never in a worker's unit).
        self.repositories.resolve_graph()?;
        let _ = self.repositories.source_cache_path();
        let workers = self.loading_phase_threads.min(pending.len());
        let pool = pattern_pool::PatternPool::<package::LoadUnit>::new(pending.len());
        let repositories = self.repositories.clone();
        // Shared by reference: every worker closure captures these Copy
        // references (the scope keeps them alive).
        let pending = &pending;
        let pool = &pool;
        let repositories = &repositories;
        // Hidden test hook (review §5): reproducible per-package jitter
        // shuffles worker completion order without changing results.
        let jitter_millis = loading_jitter_millis();
        // Hidden test hook: a worker panics on this package (the command
        // fails with an error, never a crash).
        let panic_on = std::env::var("BAZEL_RS_DEBUG_LOADING_WORKER_PANIC").ok();
        let panic_on = &panic_on;
        std::thread::scope(|scope| {
            // Should the coordinator unwind, the workers still exit (the
            // scope joins them).
            let _shutdown = pattern_pool::ShutdownOnDrop(pool);
            let mut handles = Vec::with_capacity(workers);
            let mut spawn_error = None;
            for worker in 0..workers {
                let spawn = std::thread::Builder::new()
                    .stack_size(LOADING_WORKER_STACK)
                    .spawn_scoped(scope, move || {
                        let _note = pattern_pool::PanicNote(pool);
                        while let Some(index) = pool.next() {
                            crate::debug_panic::at("loading-worker");
                            let id = &pending[index];
                            if panic_on.as_deref() == Some(id.package.as_str()) {
                                panic!("BAZEL_RS_DEBUG_LOADING_WORKER_PANIC: //{}", id.package);
                            }
                            if jitter_millis > 0 {
                                let bound = jitter_millis + 1;
                                let roll = loading_jitter_roll(index as u64, worker as u64);
                                std::thread::sleep(std::time::Duration::from_millis(roll % bound));
                            }
                            // Workers never fetch (review §1.2): asking for
                            // an unfetched repository returns the sentinel;
                            // the unit is queued again once the coordinator
                            // satisfied that demand, or re-runs inline at
                            // its commit slot (crate::engine::pattern_pool).
                            // Step C: reuse-only demand is enabled — a warm
                            // publication whose recorded inputs validate may
                            // be served on the worker (pure reads, published
                            // into the demand slot); a miss still aborts
                            // with the sentinel.
                            let guard = crate::repository_demand::no_demand();
                            let reuse = crate::repository_demand::reuse_only();
                            // The build commits every unit of the pattern
                            // (up to its first error): what its files load
                            // is fetched (reused) ahead on the speculation
                            // pool, as the coordinator's loads do.
                            let committed = crate::repository_demand::committed_unit();
                            // Its wide `.bzl` fan-outs load on helper
                            // threads (crate::loading's `bzl_helpers`).
                            let helpers = crate::loading::allow_bzl_helpers();
                            // BAZEL_RS_TIMING_TIMELINE: the worker's unit
                            // (docs/EVALUATOR.md, the pre-analysis span).
                            let span = crate::timeline::span("pattern-unit", || {
                                format!("@@{}//{}", id.repository, id.package)
                            });
                            let unit = package::evaluate_load_unit(repositories.clone(), id);
                            drop(span);
                            drop(helpers);
                            drop(committed);
                            drop(reuse);
                            drop(guard);
                            let blocked = match &unit.result {
                                Err(error) => {
                                    // What blocked it is fetched ahead.
                                    repositories.fetch_blocked_ahead(error);
                                    pattern_pool::blocker(error).map(str::to_owned)
                                }
                                Ok(_) => None,
                            };
                            pool.finish(index, unit, blocked.as_deref());
                        }
                    });
                match spawn {
                    Ok(handle) => handles.push(handle),
                    Err(error) => {
                        spawn_error = Some(format!("cannot spawn package-loading worker: {error}"));
                        break;
                    }
                }
            }
            let committed = match spawn_error {
                Some(error) => Err(error),
                None => self.commit_pattern_units(
                    ids,
                    pending,
                    pool,
                    repositories,
                    workers,
                    &mut after_commit,
                ),
            };
            // The workers exit once the coordinator left (an error
            // included) and are joined here: a worker that panicked fails
            // the command with an error, never a crash of the scope.
            pool.shutdown();
            let mut panicked = false;
            for handle in handles {
                panicked |= handle.join().is_err();
            }
            if panicked {
                return Err("parallel package loading worker panicked".to_owned());
            }
            committed
        })
    }

    /// The coordinator's part of [`Self::load_packages_parallel`].
    fn commit_pattern_units(
        &mut self,
        ids: &[PackageId],
        pending: &[PackageId],
        pool: &pattern_pool::PatternPool<package::LoadUnit>,
        repositories: &Arc<crate::repository::RepositorySet>,
        workers: usize,
        after_commit: &mut impl FnMut(&mut Self, &PackageId) -> Result<(), String>,
    ) -> Result<(), String> {
        // Commit in pattern order: the same sequence of commits — and
        // of printed output — as the sequential engine, whatever order
        // the workers finished in. Each package's follow-up (its
        // targets) runs right after its commit, interleaved exactly
        // like the sequential path, so warnings and first errors cannot
        // move. Packages already loaded before this call commit nothing
        // but still run their follow-up, like the sequential path.
        let ready = |blocked: &str| repositories.sentinel_ready(blocked);
        let mut dispatched = 0;
        for id in ids {
            let index = (pending.get(dispatched) == Some(id)).then(|| {
                dispatched += 1;
                dispatched - 1
            });
            if let Some(index) = index
                && !self.packages.contains_key(id)
            {
                let (aborted, unit) = pool.take(index, ready)?;
                // The commit, with an inline re-run of a unit that
                // needed a repository or an extension
                // (BAZEL_RS_TIMING_TIMELINE).
                let span = crate::timeline::span("pattern-commit", || {
                    format!("@@{}//{}", id.repository, id.package)
                });
                // Attempts aborted before a re-run on a worker: their
                // module events print first, as an aborted unit's
                // before its inline re-run (commit_load_unit).
                for attempt in aborted {
                    self.emit_load_prints(
                        attempt
                            .prints
                            .into_iter()
                            .filter(|event| {
                                !matches!(event, crate::loading::LoadPrintEvent::Build(_))
                            })
                            .collect(),
                    );
                }
                let committed = self.commit_load_unit(id, unit);
                drop(span);
                // The commit may have satisfied the demands later units
                // were blocked on: those re-run on the workers now.
                pool.retry_ready(ready);
                if let Err(error) = committed {
                    self.skip_package_error(load_failure(id, error))?;
                    continue;
                }
            }
            after_commit(self, id)?;
        }
        if crate::plan_timings::enabled() {
            let (retried, withdrawn, waited, wait) = pool.counts();
            crate::snapshot::diag::line_fmt(format_args!(
                "PERF-PATTERN units={} workers={workers} retried={retried} withdrawn={withdrawn} waited={waited} wait={wait:.3}s",
                pending.len()
            ));
        }
        Ok(())
    }

    /// A package of a wildcard failed to load: under a keep-going target
    /// pattern phase its error is recorded and the package skipped (its
    /// targets are not part of the pattern, docs/KEEP_GOING.md), otherwise
    /// the error fails the pattern.
    fn skip_package_error(&mut self, error: String) -> Result<(), String> {
        match &mut self.pattern_load_errors {
            Some(errors) if !crate::repository_demand::is_inline_rerun_sentinel(&error) => {
                // A BUILD file that does not compile (B110): a package with
                // errors, RecursiveDirectoryTraversalFunction's `package
                // contains errors: P` and the package's own report after
                // its errors (genuine tests/fixtures/syntax_errors).
                let report = crate::bazel_syntax::build_report(&error, |_| true);
                errors.push(error);
                match report {
                    Some(report) => {
                        errors.push(format!("package contains errors: {}", report.package));
                        errors.push(format!(
                            "package contains errors: {}: {}",
                            report.package, report.first_message
                        ));
                    }
                    None => self.pattern_missing_packages += 1,
                }
                Ok(())
            }
            _ => Err(error),
        }
    }

    /// One package load attempt (P1 loading commit order): the BUILD file
    /// and its `.bzl` graph evaluate with print output buffered into the
    /// returned unit; nothing is emitted here. The caller emits the
    /// lines at the unit's commit slot. `BAZEL_RS_LOADING_NO_DEMAND`
    /// (hidden test hook, review §5) runs the attempt under the
    /// no-demand guard, exercising the inline fallback a P2 worker
    /// exercises; a warm load demands nothing and is unaffected.
    fn load_package_attempt(&mut self, package: &PackageId) -> package::LoadUnit {
        load_package_attempt_in(&self.repositories, package)
    }

    /// Commit a loaded package (P2's commit order):
    /// validate_output_directory -> generated inserts -> packages.insert.
    fn commit_loaded_package(&mut self, package: &PackageId, rules: Package) -> Result<(), String> {
        crate::progress::package_loaded();
        let ignored = self.ignored(&package.repository)?;
        for rule in rules.values() {
            for out in &rule.outs {
                self.validate_output_directory(package, out, &ignored)
                    .map_err(|error| located(rule.location.as_deref(), error))?;
                let output = rule.label.with_name(out)?;
                self.generated
                    .insert(output, (rule.label.clone(), out.clone()));
            }
        }
        // Every rule of a package shares its load graph's functions.
        if let Some(custom) = rules.values().find_map(|rule| rule.custom.as_ref()) {
            self.loaded_functions.register(&custom.top_level_functions);
        }
        // Phase-1 prefetch: a committed package is never loaded again; the
        // targets wanted of it are followed.
        if let Some(prefetch) = &self.prefetch {
            prefetch.committed(package, &rules);
        }
        self.packages.insert(package.to_owned(), Arc::new(rules));
        Ok(())
    }

    /// Emit one load unit's buffered print events (the coordinator's
    /// replay, review §1.4 and the P2 follow-up): BUILD lines once; a
    /// module's lines — its own block, or the ones stored with its cache
    /// entry at a hit marker — only if that module's prints were not
    /// emitted yet (the emitted-`.bzl` set). The event order is the
    /// loader's DFS, so success and failure commits replay exactly the
    /// sequential loader's output. A module's lines are contiguous in
    /// the stream (one push per evaluation): the whole block prints or
    /// the whole block is skipped.
    fn emit_load_prints(&mut self, events: Vec<crate::loading::LoadPrintEvent>) {
        use crate::loading::LoadPrintEvent;
        let mut block: Option<(Label, bool)> = None;
        for event in events {
            match event {
                LoadPrintEvent::Build(line) => {
                    block = None;
                    crate::ui::note(&line);
                }
                LoadPrintEvent::Module { label, line } => {
                    let emit = match &block {
                        Some((current, emit)) if current == &label => *emit,
                        _ => self.emitted_bzl_prints.insert(label.clone()),
                    };
                    if emit {
                        // A `.bzl` module's first evaluation is the
                        // repository set's (its cache is shared).
                        let _shared = crate::ui::SharedWork::enter();
                        crate::ui::note(&line);
                    }
                    block = Some((label, emit));
                }
                LoadPrintEvent::Cached(label) => {
                    block = None;
                    if self.emitted_bzl_prints.insert(label.clone()) {
                        let _shared = crate::ui::SharedWork::enter();
                        for line in self.repositories.build_bzl_cache().prints(&label) {
                            crate::ui::note(&line);
                        }
                    }
                }
            }
        }
    }

    fn validate_output_directory(
        &self,
        package: &PackageId,
        out: &str,
        ignored: &IgnoredSubdirectories,
    ) -> Result<(), String> {
        let root = self.repositories.root(&package.repository)?;
        validate_output_directory_in(root, package, out, ignored)
    }

    /// The labels a package's rules name as inputs (the assumed input files
    /// of Package.java:893-920): resolved `srcs` of every non-macro,
    /// non-package_group rule, labels in any other native attribute or
    /// select() (Package.java:897-920), built-in attributes and select()
    /// keys/branches of Starlark rules, and the computed `package_metadata`
    /// default (Rule.getLabels visits computed defaults too; paired capture
    /// N28 B4/missing_default: `rule '//p:nope' does not exist`).
    fn package_input_labels(&self, package: &Package) -> HashSet<Label> {
        package_input_labels_in(&self.repositories, package)
    }

    /// Whether `label` is an input file target of its loaded package: an
    /// exported file, or a label one of its rules names as an input (the
    /// index is built once per package).
    fn declared_source(&mut self, label: &Label, package_id: &PackageId) -> bool {
        let package = &self.packages[package_id];
        if package.exports.contains_key(label) {
            return true;
        }
        if package.macro_names.contains(label.name.as_str()) {
            return false;
        }
        if !self.declared_inputs.contains_key(package_id) {
            let labels = self.package_input_labels(package);
            self.declared_inputs.insert(package_id.clone(), labels);
        }
        self.declared_inputs[package_id].contains(label)
    }

    /// Mutable access to a loaded package for unit tests, dropping the
    /// derived per-package indexes and memos.
    #[cfg(test)]
    fn package_mut(&mut self, package: &PackageId) -> &mut Package {
        self.declared_inputs.clear();
        self.source_targets.clear();
        self.rule_targets.clear();
        self.analyzed_sources.clear();
        Arc::make_mut(self.packages.get_mut(package).unwrap())
    }

    fn target(&mut self, label: &Label) -> Result<Target, String> {
        // BAZEL_RS_ANALYSIS=eval: the lookup belongs to the running node.
        eval::linearize::capture::access(label);
        if self.incremental.is_some() {
            self.track_access(label);
        }
        // Loaded packages are immutable: a label resolved as a source file
        // stays one (its rule, output and filesystem facts are fixed).
        let hash = {
            use std::hash::BuildHasher;
            crate::fast_hash::FxBuildHasher::default().hash_one(label)
        };
        if let Some(rule) = self.rule_targets.get(&hash)
            && rule.label == *label
        {
            return Ok(Target::Rule(rule.clone()));
        }
        if let Some(path) = self.source_targets.get(label) {
            return Ok(Target::Source(path.clone()));
        }
        let package_id = label.package_id();
        self.load_package(&package_id)?;
        if let Some(rule) = self.packages[&package_id].get(label) {
            let rule = rule.clone();
            if rule.label == *label {
                self.rule_targets
                    .entry(hash)
                    .or_insert_with(|| rule.clone());
            }
            return Ok(Target::Rule(rule));
        }
        if let Some((owner, output)) = self.generated.get(label) {
            return Ok(Target::Output(
                self.packages[&owner.package_id()][owner].clone(),
                output.clone(),
            ));
        }
        if !self.declared_source(label, &package_id) {
            return Err(self.no_such_target(label)?);
        }
        let (path, stable) = self.source_target(label)?;
        if stable {
            self.source_targets.insert(label.clone(), path.clone());
        }
        Ok(Target::Source(path))
    }

    /// The path of a declared source-file target, checking its package
    /// boundaries and recording missing files and source directories, and
    /// whether it may be memoized: a symlinked source resolves under the
    /// link policy of the repositories materialized so far, so it is not
    /// (`source_targets`); its resolution is kept in `linked_sources` with
    /// the policy's roots and reused while no root was added to them
    /// ([`SourceLookup`]).
    fn source_target(&mut self, label: &Label) -> Result<(PathBuf, bool), String> {
        let recording = crate::observed_fs::recording();
        if let Some(known) = self.linked_sources.get(label)
            && known.recorded.is_some() == recording
            && let Some(roots) = &known.roots
            && self
                .repositories
                .link_roots()
                .is_some_and(|now| Arc::ptr_eq(&now, roots))
        {
            let known = known.clone();
            // The memo rule (docs/ANALYSIS_SNAPSHOT_RECORDING.md): a hit
            // records what the miss observed.
            if let Some(observed) = &known.recorded {
                crate::observed_fs::replay_some(observed.as_ref());
            }
            known
                .side
                .apply(&mut self.missing_sources, &mut self.source_directories);
            return Ok((known.path, false));
        }
        let mut side = SourceSide::default();
        let mut roots = None;
        let repositories = &self.repositories;
        let probes = &mut *self.source_dir_probes;
        let mut lookup = || {
            source_target_with(repositories, label, probes, &mut side, &mut |repository| {
                let policy = repositories.link_policy(repository);
                roots = Some(Arc::clone(&policy.others));
                policy
            })
        };
        let clean = LinkedClean::begin();
        let (found, recorded) = if recording {
            let (found, observed) = crate::observed_fs::capture(&mut lookup);
            (found, Some(observed))
        } else {
            (lookup(), None)
        };
        // (Not in the publication-proof mode: its policies hold no roots,
        // a new empty list each time, so the entry would never be hit.)
        if clean.end(recorded.as_ref())
            && let Ok((path, false)) = &found
            && let Some(roots) = roots
            && self.repositories.link_roots().is_some()
        {
            self.linked_sources.insert(
                label.clone(),
                SourceLookup {
                    path: path.clone(),
                    side: side.clone(),
                    roots: Some(roots),
                    recorded,
                },
            );
        }
        side.apply(&mut self.missing_sources, &mut self.source_directories);
        found
    }

    /// NoSuchTargetException for an undeclared target of a loaded package:
    /// Package.getTarget (packages/Package.java:335-362) with
    /// getAlternateTargetSuggestion (:364-396) and TargetSuggester
    /// (packages/TargetSuggester.java), NoSuchTargetException.java:51.
    fn no_such_target(&self, label: &Label) -> Result<String, String> {
        no_such_target_in(
            &self.repositories,
            self.packages
                .get(&label.package_id())
                .map(|package| &**package),
            label,
        )
    }

    /// Names of a loaded package's targets (rules, outputs, exported and
    /// assumed input files), in sorted order (Packageoid.targets is an
    /// ImmutableSortedMap, packages/Packageoid.java:84).
    fn package_target_names(&self, package: &PackageId) -> BTreeSet<String> {
        package_target_names_in(
            &self.repositories,
            self.packages.get(package).map(|package| &**package),
            package,
        )
    }

    fn resolve_rule_src(&self, rule: &Rule, text: &str) -> Result<Label, String> {
        resolve_rule_src_in(&self.repositories, rule, text)
    }

    /// Target patterns (crate::target_pattern), not the query language:
    /// `query` evaluates one pattern with FilteringPolicies.NO_FILTER.
    /// `relative_directory` is the working directory below the workspace root
    /// (TargetPattern.Parser's relativeDirectory).
    pub fn select(
        &mut self,
        patterns: &[String],
        relative_directory: &str,
    ) -> Result<Vec<Label>, String> {
        self.select_filtered(patterns, relative_directory, false)
    }

    /// Build target patterns: wildcards skip rules tagged `manual`
    /// (FilteringPolicies.FILTER_MANUAL, pkgcache/FilteringPolicies.java:60-65;
    /// skyframe/TargetPatternPhaseFunction.java:293-296); literal labels stay.
    pub fn select_for_build(
        &mut self,
        patterns: &[String],
        relative_directory: &str,
    ) -> Result<Vec<Label>, String> {
        self.select_filtered(patterns, relative_directory, true)
    }

    /// TargetPatternPhaseFunction (skyframe/TargetPatternPhaseFunction.java:
    /// 300-370): every pattern is parsed, then expanded in order; a positive
    /// pattern's targets (with the command's filtering policy) are added, a
    /// negative pattern's (unfiltered, TargetPatternValue.java:63-66) removed
    /// from what was accumulated so far (`mergeAll`).
    fn select_filtered(
        &mut self,
        patterns: &[String],
        relative_directory: &str,
        filter_manual: bool,
    ) -> Result<Vec<Label>, String> {
        self.select_filtered_as(patterns, relative_directory, filter_manual, filter_manual)
    }

    /// [`Self::select_filtered`] resolving like `build` (`build`) or not,
    /// filtering `manual` rules out of positive wildcards (`filter_manual`)
    /// or not.
    fn select_filtered_as(
        &mut self,
        patterns: &[String],
        relative_directory: &str,
        filter_manual: bool,
        build: bool,
    ) -> Result<Vec<Label>, String> {
        self.failed_pattern = None;
        let mut parsed = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            match crate::target_pattern::parse(pattern, relative_directory) {
                Ok(pattern) => parsed.push(pattern),
                Err(error) => {
                    self.failed_pattern = Some((pattern.clone(), true));
                    return Err(error);
                }
            }
        }
        let mut selected = BTreeSet::new();
        for (position, pattern) in parsed.iter().enumerate() {
            let filter = filter_manual && !pattern.negative;
            self.track_pattern(Some(position));
            let targets = self.expand_pattern(pattern, filter, build);
            self.track_pattern(None);
            if targets.is_err() {
                self.failed_pattern = Some((pattern.original.clone(), false));
            }
            let targets =
                targets.map_err(|error| package_error_message(pattern, error.into_message()))?;
            if pattern.negative {
                selected.retain(|label| !targets.contains(label));
            } else {
                selected.extend(targets);
            }
        }
        Ok(selected.into_iter().collect())
    }

    /// One pattern's targets (TargetPattern.eval with
    /// RecursivePackageProviderBackedTargetPatternResolver).
    /// `build` resolves with RecursivePackageProviderBackedTargetPatternResolver,
    /// whose package errors for `:all` carry the `while parsing` prefix; the
    /// query environment reports them unwrapped (paired capture
    /// tests/fixtures/label_syntax, E/relative_in_non_package_dir).
    pub(crate) fn expand_pattern(
        &mut self,
        pattern: &crate::target_pattern::Pattern,
        filter_manual: bool,
        build: bool,
    ) -> Result<BTreeSet<Label>, PatternError> {
        use crate::target_pattern::Kind;
        use PatternError::{Loading, Parsing};
        let original = &pattern.original;
        let mut found = BTreeSet::new();
        match &pattern.kind {
            Kind::TargetsBelowDirectory { rules_only } => {
                let context = self
                    .repositories
                    .parse(&pattern.label_text("__pattern__"), "", "")
                    .map_err(Loading)?;
                // TargetPattern.TargetsBelowDirectory.eval: a directory inside
                // an ignored directory yields a warning and no targets; the
                // rest is searched with filterForDirectory'd entries.
                let ignored = self.ignored(&context.repository).map_err(Loading)?;
                if let Some(entry) = ignored.matching_entry(&context.package) {
                    self.warnings.push(format!(
                        "Pattern '{original}' was filtered out by ignored directory '{entry}'"
                    ));
                    return Ok(found);
                }
                let ignored = ignored.filter_for_directory(&context.package);
                let root = self
                    .repositories
                    .root(&context.repository)
                    .map_err(Loading)?
                    .to_path_buf();
                let skip = self.repositories.link_policy(&context.repository).blocked;
                let packages = if crate::observed_fs::is_dir(root.join(&context.package)) {
                    let discovered = workspace::discover_packages_skipping(
                        &root,
                        &context.package,
                        &ignored,
                        &skip,
                    )
                    .map_err(Loading)?;
                    crate::perf_mark("select.discovered");
                    discovered
                } else {
                    Vec::new()
                };
                // RecursivePackageProviderBackedTargetPatternResolver.java:326-329.
                if packages.is_empty() {
                    return Err(Parsing(format!(
                        "no targets found beneath '{}'",
                        context.package
                    )));
                }
                let ids: Vec<PackageId> = packages
                    .into_iter()
                    .map(|package| PackageId {
                        repository: context.repository.to_string(),
                        package,
                    })
                    .collect();
                // P2: the pattern's package loads run on the
                // loading-phase-threads pool; commits — each followed by
                // that package's targets, interleaved exactly like the
                // sequential path — stay in pattern order.
                let rules_only = *rules_only;
                self.track_pattern_packages(&ids);
                self.pattern_missing_packages = 0;
                self.load_packages_parallel(&ids, |engine, id| {
                    found.extend(engine.package_targets(id, rules_only, filter_manual)?);
                    Ok(())
                })
                .map_err(|error| Loading(under_directory(error, &context.package)))?;
                crate::perf_mark("select.loaded");
                // --keep_going: no package of the directory loaded
                // (RecursivePackageProviderBackedTargetPatternResolver:
                // genuine tests/fixtures/syntax_errors, a `.bzl` file that
                // does not compile).
                if self.pattern_load_errors.is_some() && self.pattern_missing_packages == ids.len()
                {
                    return Err(Parsing(format!(
                        "no targets found beneath '{}'",
                        context.package
                    )));
                }
            }
            Kind::TargetsInPackage {
                suffix,
                absolute,
                rules_only,
            } => {
                let id = self
                    .repositories
                    .parse(&pattern.label_text("__pattern__"), "", "")
                    .map_err(Loading)?
                    .package_id();
                // TargetsInPackage.getWildcardConflict (TargetPattern.java:
                // 524-560): an absolute `:all` naming an existing target.
                if *absolute
                    && let Some(kind) = self.existing_target_kind(&id, suffix).map_err(Loading)?
                {
                    self.warnings.push(format!(
                        "The target pattern '{original}' is ambiguous: ':{suffix}' is both a wildcard, and the name of an existing {kind}; using the latter interpretation"
                    ));
                    found.insert(Label {
                        repository: id.repository.as_str().into(),
                        package: id.package.as_str().into(),
                        name: suffix.as_str().into(),
                    });
                    return Ok(found);
                }
                self.track_pattern_packages(std::slice::from_ref(&id));
                // TargetPatternResolverUtil.getParsingErrorMessage
                // (pkgcache/TargetPatternResolverUtil.java:33-39).
                self.load_package(&id).map_err(|error| {
                    Loading(if build {
                        while_parsing(original, error, &id)
                    } else {
                        error
                    })
                })?;
                found.extend(
                    self.package_targets(&id, *rules_only, filter_manual)
                        .map_err(Loading)?,
                );
            }
            Kind::SingleTarget { target } => {
                let label = self
                    .repositories
                    .parse(&pattern.label_text(target), "", "")
                    .map_err(Loading)?;
                self.target(&label).map_err(Loading)?;
                found.insert(label);
            }
            Kind::PathAsTarget { path } => {
                let label = self.path_as_target(path)?;
                self.target(&label).map_err(Loading)?;
                found.insert(label);
            }
        }
        Ok(found)
    }

    /// InterpretPathAsTarget.eval (cmdline/TargetPattern.java:348-383): the
    /// path itself as a package (its default target), else the longest
    /// package prefix owning the rest as a file target.
    fn path_as_target(&mut self, path: &str) -> Result<Label, PatternError> {
        use PatternError::{Loading, Parsing};
        let root = self.repositories.root("").map_err(Loading)?.to_path_buf();
        let ignored = self.ignored("").map_err(Loading)?;
        let is_package = |package: &str| -> Result<bool, PatternError> {
            Ok(ignored.matching_entry(package).is_none()
                && workspace::is_package(&root, package).map_err(Loading)?)
        };
        let pieces: Vec<&str> = path.split('/').collect();
        if is_package(path)? {
            return Label::parse_canonical(&format!("//{path}:{}", pieces[pieces.len() - 1]))
                .map_err(Parsing);
        }
        for split in (0..pieces.len()).rev() {
            let package = pieces[..split].join("/");
            if is_package(&package)? {
                let target = pieces[split..].join("/");
                return Label {
                    repository: Default::default(),
                    package: package.into(),
                    name: Default::default(),
                }
                .with_name(&target)
                .map_err(Parsing);
            }
        }
        Err(Parsing(format!(
            "couldn't determine target from filename '{path}'"
        )))
    }

    /// `Target.getTargetKind` of an existing target `name` of package `id`,
    /// or None when the package or target does not exist
    /// (RecursivePackageProviderBackedTargetPatternResolver.getTargetOrNull,
    /// :117-128).
    fn existing_target_kind(
        &mut self,
        id: &PackageId,
        name: &str,
    ) -> Result<Option<String>, String> {
        if self.load_package(id).is_err() {
            return Ok(None);
        }
        let label = Label {
            repository: id.repository.as_str().into(),
            package: id.package.as_str().into(),
            name: name.into(),
        };
        if !self.package_target_names(id).contains(name) {
            return Ok(None);
        }
        Ok(match self.target(&label) {
            Ok(Target::Rule(rule)) if matches!(rule.kind, RuleKind::PackageGroup(_)) => {
                Some("package group".to_owned())
            }
            Ok(Target::Rule(rule)) => Some(format!("{} rule", rule.rule_class_name())),
            Ok(Target::Output(..)) => Some("generated file".to_owned()),
            Ok(Target::Source(_)) => Some("source file".to_owned()),
            Err(_) => None,
        })
    }

    /// TargetPatternResolverUtil.resolvePackageTargets
    /// (pkgcache/TargetPatternResolverUtil.java:40-51) of a loaded package:
    /// its rules (`rules_only`, FilteringPolicies.RULES_ONLY: package groups
    /// are no rules) or every target, without `manual` rules under
    /// FILTER_MANUAL.
    fn package_targets(
        &self,
        id: &PackageId,
        rules_only: bool,
        filter_manual: bool,
    ) -> Result<Vec<Label>, String> {
        let package = &self.packages[id];
        let rules = package
            .values()
            .filter(|rule| !(rules_only && matches!(rule.kind, RuleKind::PackageGroup(_))))
            .filter(|rule| !(filter_manual && rule.is_manual()))
            .map(|rule| rule.label.clone());
        if rules_only {
            return Ok(rules.collect());
        }
        let manual: BTreeSet<&str> = package
            .values()
            .filter(|rule| filter_manual && rule.is_manual())
            .map(|rule| rule.label.name.as_str())
            .collect();
        let root = self.repositories.root(&id.repository)?;
        // The BUILD file is the package's first input file target
        // (Package.Builder, packages/Package.java).
        let build = workspace::package_build_file(root, &id.package)?;
        let build_name = build
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("BUILD")
            .to_owned();
        let mut names = self.package_target_names(id);
        names.insert(build_name);
        Ok(names
            .into_iter()
            .filter(|name| !manual.contains(name.as_str()))
            .map(|name| Label {
                repository: id.repository.as_str().into(),
                package: id.package.as_str().into(),
                name: name.into(),
            })
            .collect())
    }

    fn resolve_group(
        &mut self,
        label: &Label,
        active: &mut Vec<Label>,
    ) -> Result<Arc<GroupNode>, String> {
        let _shared = incremental::SharedScope::enter("resolve_group");
        let package = label.package_id();
        self.load_package(&package)?;
        let Some(rule) = self.packages[&package].get(label) else {
            // Preserve existing missing/source/output diagnostics, but never
            // analyze a callback or fabricate a source from an include edge.
            self.target(label)?;
            return Err(format!("{label} does not refer to a package group"));
        };
        let RuleKind::PackageGroup(definition) = &rule.kind else {
            return Err(format!("{label} does not refer to a package group"));
        };
        // Cache hits cannot bypass actual target kind or symbolic ownership.
        check_macro_namespace(rule, label)?;
        if let Some(node) = self.group_nodes.get(label) {
            return Ok(Arc::clone(node));
        }
        if active.contains(label) {
            return Err(format!("package group include cycle at {label}"));
        }
        if active.len() >= 256 {
            return Err("package group DAG exceeds depth limit 256 path nodes".into());
        }
        // Repeated edges consume budget too, BEFORE allocating the edge vector.
        self.group_budget.charge_once(label, definition)?;
        // Keep the declaration alive across recursive package loading without
        // copying its specifications or include labels. Cache hits above do not
        // even clone this Arc. The sole local payload copy is precharged above.
        let definition = Arc::clone(definition);
        active.push(label.clone());
        let result = (|| {
            let mut includes = Vec::with_capacity(definition.includes.len());
            for edge in &definition.includes {
                includes.push(self.resolve_group(edge, active)?);
            }
            // Cached child heights are checked by the constructor, independently
            // of this traversal's active depth.
            let node = Arc::new(GroupNode::new(
                Arc::new(definition.own_specs.clone()),
                includes,
            )?);
            self.group_nodes.insert(label.clone(), node.clone());
            Ok(node)
        })();
        active.pop();
        result
    }

    /// [`Self::resolve_group`] without loading, charging the budget or
    /// memoizing (a frozen walk's worker): `None` when only the coordinator
    /// can answer (a package not loaded, an error, the depth limit).
    pub(super) fn resolve_group_readonly(
        &self,
        label: &Label,
        active: &mut Vec<Label>,
    ) -> Option<Arc<GroupNode>> {
        let rule = self.packages.get(&label.package_id())?.get(label)?;
        let RuleKind::PackageGroup(definition) = &rule.kind else {
            return None;
        };
        check_macro_namespace(rule, label).ok()?;
        if let Some(node) = self.group_nodes.get(label) {
            return Some(Arc::clone(node));
        }
        if active.contains(label) || active.len() >= 255 {
            return None;
        }
        active.push(label.clone());
        let node = (|| {
            let mut includes = Vec::with_capacity(definition.includes.len());
            for edge in &definition.includes {
                includes.push(self.resolve_group_readonly(edge, active)?);
            }
            GroupNode::new(Arc::new(definition.own_specs.clone()), includes)
                .ok()
                .map(Arc::new)
        })();
        active.pop();
        node
    }

    fn source_visibility(&self, label: &Label) -> Visibility {
        crate::package::source_visibility(&self.packages[&label.package_id()], label)
    }

    /// Resolve every effective group reference, even when a pure scope or the
    /// same-authority fast path would already grant access. Roots pass None:
    /// their outgoing visibility dependencies are validated, not access-checked.
    fn visible(
        &mut self,
        visibility: &Visibility,
        declaring: &PackageId,
        requesting: Option<&PackageId>,
    ) -> Result<bool, String> {
        let mut group_grant = false;
        for label in visibility.group_labels() {
            let node = self.resolve_group(label, &mut Vec::new())?;
            group_grant |= requesting.is_some_and(|package| node.contains(package));
        }
        Ok(
            requesting
                .is_none_or(|package| visibility.allows_in(declaring, package) || group_grant),
        )
    }

    /// The base target's resolved toolchains an aspect may propagate to
    /// (AspectFunction.getBaseTargetToolchainContexts over the default
    /// context and the exec groups' contexts): each resolved
    /// implementation once per type, with the type label and its requested
    /// aliases.
    fn base_target_toolchains(
        &self,
        key: &ConfiguredTargetKey,
    ) -> Vec<(ConfiguredTargetKey, Vec<Label>)> {
        let mut result: Vec<(ConfiguredTargetKey, Vec<Label>)> = Vec::new();
        let contexts = self
            .toolchain_contexts
            .get(key)
            .map(Arc::as_ref)
            .into_iter()
            .chain(
                self.exec_group_contexts
                    .get(key)
                    .into_iter()
                    .flat_map(|groups| {
                        groups
                            .groups
                            .iter()
                            .filter_map(|group| group.context.as_ref())
                    }),
            );
        for context in contexts {
            for (info, implementation) in &context.resolved {
                let mut labels = vec![info.type_label.clone()];
                for (requested, requested_info) in &context.requested {
                    if requested_info.type_label == info.type_label && !labels.contains(requested) {
                        labels.push(requested.clone());
                    }
                }
                let implementation = context.implementation_key(implementation.clone(), key.config);
                if !result
                    .iter()
                    .any(|(seen, seen_labels)| *seen == implementation && *seen_labels == labels)
                {
                    result.push((implementation, labels));
                }
            }
        }
        result
    }

    /// ResolvedToolchainContext.load (analysis/ResolvedToolchainContext.java:48-110)
    /// with ConfiguredTargetFunction.java:348-366 for one exec group: the
    /// ToolchainInfo of each resolved implementation (through an alias),
    /// else TargetNotToolchainException. `None` is a context that needed no
    /// platform: no toolchains.
    fn load_toolchain_context(
        &self,
        rule: &Rule,
        config: ConfigId,
        context: Option<&UnloadedToolchainContext>,
        target_description: &str,
        reads: &dyn PlanReads,
    ) -> Result<crate::toolchain_info::ToolchainContextData, String> {
        let mut toolchains = BTreeMap::new();
        let mut requested = Vec::new();
        if let Some(context) = context {
            for (info, implementation) in &context.resolved {
                let Some(provider) = reads.provider(
                    &context.implementation_key(implementation.clone(), config),
                    crate::toolchain_info::PROVIDER_ID,
                ) else {
                    return Err(self.toolchain_error(
                        rule,
                        config,
                        "",
                        &crate::toolchains::not_a_toolchain(&info.type_label, implementation),
                    ));
                };
                toolchains.insert(info.type_label.clone(), provider);
            }
            requested = context
                .requested
                .iter()
                .map(|(label, info)| (label.clone(), info.type_label.clone()))
                .collect();
        }
        Ok(crate::toolchain_info::ToolchainContextData {
            target_description: target_description.to_owned(),
            requested,
            toolchains,
            repositories: self.repositories.clone(),
        })
    }

    /// ExecGroupCollection.Builder.build (analysis/ExecGroupCollection.java:52-64),
    /// run by RuleContext.Builder.build (analysis/RuleContext.java:1491-1531)
    /// before the implementation: per exec group of the ToolchainCollection
    /// (`None` for a rule without toolchain resolution), its execution
    /// platform (the host platform natively) and combined exec properties;
    /// an exec_properties key naming an unknown group is an
    /// InvalidExecGroupException at the target's location
    /// (ConfiguredTargetFunction.java:390-395, 468-469).
    fn action_execution_table(
        &self,
        rule: &Rule,
        key: &ConfiguredTargetKey,
        groups: Option<&crate::exec_groups::TargetExecGroups>,
    ) -> Result<Vec<crate::exec_groups::ActionExecution>, String> {
        let config = key.config;
        let raw = match rule.custom.as_ref().and_then(|custom| {
            custom
                .declaration
                .builtin
                .target
                .attrs
                .get("exec_properties")
        }) {
            None => Vec::new(),
            Some(crate::custom_rule::AttrValue::StringDict(entries)) => entries.clone(),
            Some(_) => {
                return Err(located(
                    rule.location.as_deref(),
                    "a configurable exec_properties value is not supported by the native profile"
                        .to_owned(),
                ));
            }
        };
        self.execution_table(
            config,
            &raw,
            self.toolchain_contexts.get(key).map(Arc::as_ref),
            groups,
            &self.display_form(&rule.label),
        )
        .map_err(|error| located(rule.location.as_deref(), error))
    }

    /// The per-exec-group execution platform and combined exec properties
    /// of a ToolchainCollection (`groups`, `None` without toolchain
    /// resolution; `default` its default group's context) over the raw
    /// `exec_properties` (ExecGroupCollection.Builder.build); `target`
    /// names the target in an InvalidExecGroupException.
    fn execution_table(
        &self,
        config: ConfigId,
        raw: &[(String, String)],
        default: Option<&UnloadedToolchainContext>,
        groups: Option<&crate::exec_groups::TargetExecGroups>,
        target: &str,
    ) -> Result<Vec<crate::exec_groups::ActionExecution>, String> {
        let host = self.configurations.get(config).native.host_platform.clone();
        // The execution platform of a context; a context that needed no
        // platform runs on the host platform, whose properties are known
        // once it was resolved (the default host platform has none).
        let platform_of = |context: Option<&UnloadedToolchainContext>| match context {
            Some(context) => (
                context.exec_platform.label.clone(),
                context.exec_platform.exec_properties.clone(),
                Some(context.exec_platform.constraints.clone()),
                Some(Arc::new((
                    context.exec_platform.exec_properties.clone(),
                    context.exec_platform.remote_execution_properties.clone(),
                ))),
            ),
            None => {
                let (properties, constraints, platform) = match self
                    .platforms
                    .get(&ConfiguredTargetKey::new(host.clone(), config))
                {
                    Some(Ok(info)) => (
                        info.exec_properties.clone(),
                        Some(info.constraints.clone()),
                        Some(Arc::new((
                            info.exec_properties.clone(),
                            info.remote_execution_properties.clone(),
                        ))),
                    ),
                    _ => (Vec::new(), None, None),
                };
                (host.clone(), properties, constraints, platform)
            }
        };
        let mut platforms = Vec::new();
        if let Some(groups) = groups {
            platforms.push((
                crate::exec_groups::DEFAULT_EXEC_GROUP_NAME.to_owned(),
                platform_of(default),
            ));
            for group in &groups.groups {
                platforms.push((group.name.clone(), platform_of(group.context.as_ref())));
            }
        }
        let collection = platforms
            .iter()
            .map(
                |(name, (_, properties, _, _))| crate::exec_groups::GroupPlatform {
                    name,
                    platform_properties: properties,
                },
            )
            .collect::<Vec<_>>();
        let combined = crate::exec_groups::combined_exec_properties(
            groups.map(|_| collection.as_slice()),
            raw,
            target,
        )
        .map_err(|error| error.to_string())?;
        Ok(combined
            .into_iter()
            .map(|(name, properties)| {
                let execution = platforms.iter().find(|(group, _)| *group == name);
                let platform =
                    execution.map_or_else(|| host.clone(), |(_, (label, _, _, _))| label.clone());
                crate::exec_groups::ActionExecution {
                    exec_group: name,
                    platform,
                    properties,
                    constraints: execution
                        .and_then(|(_, (_, _, constraints, _))| constraints.clone()),
                    platform_properties: execution
                        .and_then(|(_, (_, _, _, platform))| platform.clone()),
                }
            })
            .collect())
    }

    /// RuleConfiguredTargetBuilder.handleAllowlistChecker for the Starlark
    /// function transition allowlist (analysis/RuleConfiguredTargetBuilder.java:104-112,
    /// 299-320; StarlarkRuleClassFunctions.java:2052-2057): after the
    /// implementation, a rule with a Starlark transition must be
    /// instantiated in (INSTANCE) or defined in (DEFINITION) a package of
    /// its `_allowlist_function_transition` package group
    /// (Allowlist.isAvailableFor, analysis/Allowlist.java:62-98), else the
    /// rule error `Non-allowlisted use of Starlark transition`.
    fn check_transition_allowlist(
        &mut self,
        rule: &Rule,
        key: &ConfiguredTargetKey,
        configured: &ConfiguredNodes,
    ) -> Result<(), String> {
        let Some(custom) = &rule.custom else {
            return Ok(());
        };
        self.check_extend_allowlist(rule, key, configured)?;
        // analysis_test_transitions need no allowlist (StarlarkAttrModule.java:489-498).
        if custom
            .transitions
            .values()
            .all(crate::rule_declarations::is_analysis_test_transition)
        {
            return Ok(());
        }
        // Allowlist.getAttributeNameFromAllowlistName: `$whitelist_` then
        // `$allowlist_` (analysis/Allowlist.java:140-144).
        let Some((name, text)) = [
            "_whitelist_function_transition",
            "_allowlist_function_transition",
        ]
        .into_iter()
        .find_map(|name| match custom.attrs.get(name) {
            Some(crate::custom_rule::AttrValue::Label(Some(text))) => Some((name, text)),
            _ => None,
        }) else {
            return Err(format!(
                "{}: the function transition allowlist attribute has no value; {}",
                rule.label,
                crate::rule_declarations::NOT_ANALYZED
            ));
        };
        let label = self.resolve_rule_src(rule, text)?;
        let edge_cfg = match custom.schema.get(name).map(|spec| &spec.declaration.cfg) {
            Some(crate::rule_declarations::Cfg::Exec(group)) => EdgeCfg::Exec(
                group
                    .clone()
                    .filter(|g| g != crate::exec_groups::DEFAULT_EXEC_GROUP_NAME),
            ),
            Some(cfg) if cfg.is_split() => EdgeCfg::Starlark(name.to_owned()),
            _ => EdgeCfg::Target,
        };
        let edge_configs = self.analyzed_edge_configurations(key, &edge_cfg)?;
        for edge_config in edge_configs.ids() {
            let actual = self
                .forwarded_actual(
                    configured,
                    &ConfiguredTargetKey::new(label.clone(), edge_config),
                )
                .unwrap_or_else(|| label.clone());
            let group = match self.target(&actual)? {
                Target::Rule(group) if matches!(group.kind, RuleKind::PackageGroup(_)) => {
                    self.resolve_group(&actual, &mut Vec::new())?
                }
                _ => {
                    return Err(format!(
                        "{}: the function transition allowlist {} is not a package_group (a PackageSpecificationProvider that is not a package_group is not modelled natively)",
                        rule.label,
                        crate::rule_declarations::canonical_form(&actual)
                    ));
                }
            };
            let definition =
                Label::parse_canonical(&custom.declaration.definition_environment_label)?;
            if group.contains(&rule.label.package_id()) || group.contains(&definition.package_id())
            {
                continue;
            }
            return Err(located(
                rule.location.as_deref(),
                format!(
                    "in {} rule {}: Non-allowlisted use of Starlark transition",
                    rule.rule_class_name(),
                    crate::rule_declarations::canonical_form(&rule.label)
                ),
            ));
        }
        Ok(())
    }

    /// RuleConfiguredTargetBuilder.handleAllowlistChecker for
    /// EXTEND_RULE_ALLOWLIST_CHECKER (StarlarkRuleClassFunctions.java:2068-2073,
    /// LocationCheck.DEFINITION): a rule extending a rule with an
    /// extend-rule allowlist (`_allowlist_extend_rule`) must be defined in
    /// a package of it, else the rule error `Non-allowlisted attempt to
    /// extend a rule.`
    fn check_extend_allowlist(
        &mut self,
        rule: &Rule,
        key: &ConfiguredTargetKey,
        configured: &ConfiguredNodes,
    ) -> Result<(), String> {
        let Some(custom) = &rule.custom else {
            return Ok(());
        };
        let name = crate::custom_rule::EXTEND_RULE_ALLOWLIST_ATTRIBUTE;
        let Some(crate::custom_rule::AttrValue::Label(Some(text))) = custom.attrs.get(name) else {
            return Ok(());
        };
        if !custom.schema.contains_key(name) {
            return Ok(());
        }
        let label = self.resolve_rule_src(rule, text)?;
        let edge_configs = self.analyzed_edge_configurations(key, &EdgeCfg::Exec(None))?;
        for edge_config in edge_configs.ids() {
            let actual = self
                .forwarded_actual(
                    configured,
                    &ConfiguredTargetKey::new(label.clone(), edge_config),
                )
                .unwrap_or_else(|| label.clone());
            let group = match self.target(&actual)? {
                Target::Rule(group) if matches!(group.kind, RuleKind::PackageGroup(_)) => {
                    self.resolve_group(&actual, &mut Vec::new())?
                }
                _ => {
                    return Err(format!(
                        "{}: the extend-rule allowlist {} is not a package_group (a PackageSpecificationProvider that is not a package_group is not modelled natively)",
                        rule.label,
                        crate::rule_declarations::canonical_form(&actual)
                    ));
                }
            };
            let definition =
                Label::parse_canonical(&custom.declaration.definition_environment_label)?;
            if group.contains(&definition.package_id()) {
                continue;
            }
            return Err(located(
                rule.location.as_deref(),
                format!(
                    "in {} rule {}: Non-allowlisted attempt to extend a rule.",
                    rule.rule_class_name(),
                    crate::rule_declarations::canonical_form(&rule.label)
                ),
            ));
        }
        Ok(())
    }

    /// The alias chain from `label` (AliasProvider.getAliasChain) and its
    /// end (AliasConfiguredTarget.getLabel, rules/AliasConfiguredTarget.java:178-185).
    fn alias_chain(
        &self,
        configured: &ConfiguredNodes,
        config: ConfigId,
        label: &Label,
    ) -> (Vec<Label>, Label) {
        let mut chain = Vec::new();
        let mut current = label.clone();
        while let Some(actual) = configured
            .get(&ConfiguredTargetKey::new(current.clone(), config))
            .and_then(|node| node.actual.clone())
        {
            if chain.contains(&current) {
                break;
            }
            chain.push(current);
            current = actual;
        }
        (chain, current)
    }

    /// The BuildSettingProvider of a build-setting rule: Starlark rules with
    /// `build_setting` (RuleConfiguredTargetBuilder.java:250-259) and
    /// label_flag/label_setting (NODEP_LABEL, LabelBuildSettings.java:97).
    fn build_setting_info(&self, rule: &Rule) -> Result<Option<BuildSettingInfo>, String> {
        if let Some(custom) = &rule.custom
            && let Some(setting) = &custom.build_setting
        {
            return Ok(Some(BuildSettingInfo {
                label: rule.label.clone(),
                // An allow_multiple string setting holds a list of strings
                // (crate::build_settings::BuildSetting::allow_multiple).
                ty: if setting.allow_multiple {
                    SettingType::StringList
                } else {
                    SettingType::of(setting.kind)
                },
                default: crate::analysis::setting_default(custom)
                    .map_err(|error| format!("{}: {error}", rule.label))?,
                is_flag: setting.flag,
                repeatable: setting.repeatable || setting.allow_multiple,
                allow_multiple: setting.allow_multiple,
                scope: custom.declaration.explicit_scope.clone(),
            }));
        }
        let RuleKind::Native(kind @ ("label_flag" | "label_setting")) = rule.kind else {
            return Ok(None);
        };
        let Some(crate::custom_rule::AttrValue::Label(Some(default))) = rule
            .native
            .as_ref()
            .and_then(|native| native.attrs.get("build_setting_default"))
        else {
            return Err(format!(
                "internal error: {kind} {} has no build_setting_default",
                rule.label
            ));
        };
        Ok(Some(BuildSettingInfo {
            label: rule.label.clone(),
            ty: SettingType::Label,
            default: SettingValue::Label(self.resolve_rule_src(rule, default)?),
            is_flag: kind == "label_flag",
            repeatable: false,
            allow_multiple: false,
            // The native `scope` attribute (rules/LabelBuildSettings.java:93-96)
            // is stored only when explicitly specified.
            scope: match rule
                .native
                .as_ref()
                .and_then(|native| native.attrs.get("scope"))
            {
                Some(crate::custom_rule::AttrValue::String(scope)) => {
                    crate::starlark_options::ScopeAttribute::Value(scope.clone())
                }
                _ => crate::starlark_options::ScopeAttribute::Unspecified,
            },
        }))
    }

    /// RuleContext.Builder.validateDirectPrerequisiteType for an attribute
    /// that allows no files (analysis/RuleContext.java:1845-1880): the end of
    /// the alias chain must be a rule. A missing input file is `rule 'L' does
    /// not exist` (`target` when the name has a `.`); a file is `KIND 'L' is
    /// misplaced here (expected no files)` with the alias description
    /// (RuleContext.java:1819-1830, AliasProvider.java:123-148).
    fn no_files_error<C: prepare::Lookup + ?Sized>(
        cx: &mut C,
        chain: &[Label],
        actual: &Label,
    ) -> Result<Option<String>, String> {
        let target = cx.target(actual);
        no_files_error_for(chain, actual, target)
    }

    /// The genrule `toolchains` prerequisites (GenRuleBaseRule.java:322-333):
    /// no files (validateDirectPrerequisiteType), and rules must provide
    /// TemplateVariableInfo or ToolchainTypeInfo
    /// (RuleContext.checkRuleDependencyMandatoryProviders, analysis/RuleContext.java:2070-2095),
    /// attribute errors at the rule's location.
    fn genrule_toolchains_errors(
        &mut self,
        rule: &Rule,
        config: ConfigId,
        configured: &ConfiguredNodes,
        custom_providers: &KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>,
    ) -> Result<(), String> {
        let Some(native) = &rule.native else {
            return Ok(());
        };
        let shown = crate::rule_declarations::canonical_form(&rule.label);
        let mut errors = Vec::new();
        for text in native.labels("toolchains") {
            let dependency = self.resolve_rule_src(rule, &text)?;
            let (chain, actual) = self.alias_chain(configured, config, &dependency);
            let error = match self.target(&actual)? {
                Target::Rule(_) => {
                    let template = custom_providers
                        .get(&ConfiguredTargetKey::new(dependency.clone(), config))
                        .is_some_and(|providers| {
                            providers.contains_key(crate::template_variable_info::PROVIDER_ID)
                        });
                    let toolchain_type = configured
                        .get(&ConfiguredTargetKey::new(actual.clone(), config))
                        .is_some_and(|node| node.toolchain_type.is_some());
                    (!template && !toolchain_type).then(|| {
                        format!(
                            "'{}' does not have mandatory providers: 'TemplateVariableInfo' or 'ToolchainTypeInfo'",
                            crate::rule_declarations::canonical_form(&actual)
                        )
                    })
                }
                _ => Self::no_files_error(self, &chain, &actual)?,
            };
            if let Some(error) = error {
                errors.push(
                    crate::rule_errors::RuleEvents {
                        rule_class: "genrule",
                        label: &shown,
                    }
                    .attribute_message("toolchains", &error),
                );
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(crate::rule_errors::located_events(
                rule.location.as_deref(),
                errors,
            ))
        }
    }

    /// `package_metadata` allows no files (`allowedFileTypes(FileTypeSet.NO_FILE)`,
    /// analysis/BaseRuleClasses.java:291-297): every file prerequisite is an
    /// attribute error `in package_metadata attribute of KIND rule L: ...`
    /// (unlocated; the caller reports them at the rule's location). The
    /// edges are analyzed in the no-config configuration.
    fn package_metadata_errors<C: prepare::Lookup + ?Sized>(
        cx: &mut C,
        rule: &Rule,
        configured: &ConfiguredNodes,
    ) -> Result<Vec<String>, String> {
        let mut errors = Vec::new();
        if rule.package_metadata.is_empty() {
            return Ok(errors);
        }
        let no_config = cx.no_config()?;
        let shown = crate::rule_declarations::canonical_form(&rule.label);
        for text in &rule.package_metadata {
            let dependency = cx.engine().resolve_rule_src(rule, text)?;
            let (chain, actual) = cx.engine().alias_chain(configured, no_config, &dependency);
            if let Some(error) = Self::no_files_error(cx, &chain, &actual)? {
                errors.push(format!(
                    "in package_metadata attribute of {} rule {shown}: {error}",
                    rule.rule_class_name()
                ));
            }
        }
        Ok(errors)
    }

    /// RuleContext.Builder.validateDirectPrerequisite for a file at the end
    /// of the alias chain of an attribute with an extension list
    /// (analysis/RuleContext.java:2165-2172): validateDirectPrerequisiteType
    /// (:1845-1886) tests the label name, so a mismatch is `target 'L' does
    /// not exist` for a missing input file (the set is never NO_FILE) or `KIND
    /// 'L' is misplaced here (expected TYPES)`; then
    /// validateDirectPrerequisiteFileTypes (:1945-1994) tests the file's
    /// own name (FileConfiguredTarget.java:94-96). Rules are checked against
    /// their files to build at analysis (crate::analysis).
    fn file_type_errors<C: prepare::Lookup + ?Sized>(
        cx: &mut C,
        chain: &[Label],
        actual: &Label,
        spec: &crate::custom_rule::AttrSpec,
        name: &str,
        rule_class: &str,
    ) -> Result<Vec<String>, String> {
        let allowed = spec.allowed_file_types();
        let shown = crate::rule_declarations::canonical_form(actual);
        let kind = match cx.target(actual)? {
            Target::Rule(_) => return Ok(Vec::new()),
            Target::Source(path) => {
                if !allowed.matches(&actual.name)
                    && crate::observed_fs::symlink_metadata(&path).is_err()
                {
                    None
                } else {
                    Some("source file")
                }
            }
            Target::Output(..) => Some("generated file"),
        };
        let mut errors = Vec::new();
        if !allowed.matches(&actual.name) {
            errors.push(match kind {
                Some(kind) => format!(
                    "{} is misplaced here (expected {allowed})",
                    describe_with_aliases(chain, actual, kind)
                ),
                None => format!("target '{shown}' does not exist"),
            });
        }
        let file_name = actual.name.rsplit('/').next().unwrap_or(&actual.name);
        errors.extend(spec.produced_file_type_error(
            name,
            rule_class,
            || shown.as_str(),
            std::iter::once(file_name),
        ));
        Ok(errors)
    }

    /// RuleContext.Builder.build for a Starlark rule, after its prerequisites
    /// are analyzed and before the implementation runs
    /// (analysis/RuleContext.java:1491-1503): createTargetMap validates every
    /// prerequisite of every attribute, in attribute declaration order then
    /// prerequisite order (validateDirectPrerequisite, :1708-1740,
    /// 2165-2172), then validateExtraPrerequisites reports empty attributes
    /// and duplicate labels (:2102-2113, 1532-1568). Every error is an
    /// attribute error `in A attribute of KIND rule L: ...` at the rule's
    /// location, all reported; identical events are reported once (a
    /// configured target's events are a NestedSet, whose builder keeps one
    /// of equal elements: skyframe/SkyFunctionEnvironment.java:318-321,
    /// collect/nestedset/NestedSetBuilder.java:43, 86).
    ///
    /// Without `allow_files` a Starlark label attribute allows no files and
    /// checks labels strictly (StarlarkAttrModule.java:431-445,
    /// Attribute.java:2349); extension lists check file prerequisites by
    /// name (file_type_errors); other prerequisites are checked against their
    /// providers and files to build (analysis::prerequisite_errors).
    fn starlark_prerequisite_errors<C: prepare::Lookup + ?Sized>(
        cx: &mut C,
        rule: &Rule,
        key: &ConfiguredTargetKey,
        exec_config: ConfigId,
        configured: &ConfiguredNodes,
        targets: &BTreeMap<String, DependencyTarget>,
    ) -> Result<(), String> {
        let Some(custom) = &rule.custom else {
            return Ok(());
        };
        let config = key.config;
        let shown = crate::rule_declarations::canonical_form(&rule.label);
        let consumer = analysis::Consumer {
            rule_class: rule.rule_class_name(),
            label: &shown,
        };
        let events = crate::rule_errors::RuleEvents {
            rule_class: rule.rule_class_name(),
            label: &shown,
        };
        let prefix = |name: &str, spec: &crate::custom_rule::AttrSpec| {
            events.attribute_message(&crate::custom_rule::attribute_message_name(name, spec), "")
        };
        // The built-in `package_metadata` attribute precedes the rule's own
        // attributes in the rule class (BaseRuleClasses.java:291-297); its
        // no-config prerequisites are file-checked first (N28c).
        let mut errors = Self::package_metadata_errors(cx, rule, configured)?;
        // The edges' testonly errors the phase-1 walk suppressed under
        // `--allow_analysis_failures` (ConfiguredNode::suppressed_testonly).
        if let Some(node) = configured.get(key) {
            errors.extend(node.suppressed_testonly.iter().cloned());
        }
        // The built-in `toolchains` attribute follows (StarlarkRuleClassFunctions.baseRule,
        // :159-194): TemplateVariableInfo rules, no files.
        let toolchains_spec = crate::custom_rule::toolchains_attribute_spec();
        for text in custom.declaration.builtin.target.labels("toolchains") {
            let dependency = cx.engine().resolve_rule_src(rule, &text)?;
            let (chain, actual) = cx.engine().alias_chain(configured, config, &dependency);
            let found = match cx.target(&actual)? {
                Target::Rule(_) => {
                    let map_key = analysis::dependency_key(&dependency.to_string(), false);
                    let target = targets.get(&map_key).ok_or_else(|| {
                        format!(
                            "internal error: prerequisite {map_key} of {shown} (attribute toolchains) has no analyzed dependency entry"
                        )
                    })?;
                    // N50's allow_rules texts describe the target with its
                    // alias chain (AliasProvider.describeTargetWithAliases).
                    let described = target.rule_class.as_ref().map(|class| {
                        describe_with_aliases(&chain, &actual, &format!("{class} rule"))
                    });
                    analysis::prerequisite_errors(
                        "toolchains",
                        &toolchains_spec,
                        target,
                        consumer,
                        described.as_deref(),
                    )
                }
                _ => Self::no_files_error(cx, &chain, &actual)?
                    .into_iter()
                    .collect(),
            };
            for error in found {
                errors.push(format!("{}{error}", prefix("toolchains", &toolchains_spec)));
            }
        }
        for name in &custom.declaration.attr_order {
            let (Some(spec), Some(value)) = (custom.schema.get(name), custom.attrs.get(name))
            else {
                continue;
            };
            let allowed = spec.allowed_file_types();
            let labels = match value {
                crate::custom_rule::AttrValue::Label(Some(label)) => vec![label.clone()],
                crate::custom_rule::AttrValue::Labels(labels) => labels.clone(),
                // DictType.visitLabels of LabelKeyedDictType: the keys
                // (packages/Type.java:504-514, BuildType.java:436-439).
                crate::custom_rule::AttrValue::LabelKeyedStringDict(entries) => {
                    entries.iter().map(|(label, _)| label.clone()).collect()
                }
                crate::custom_rule::AttrValue::StringKeyedLabelDict(entries) => {
                    entries.iter().map(|(_, label)| label.clone()).collect()
                }
                crate::custom_rule::AttrValue::LabelListDict(entries) => entries
                    .iter()
                    .flat_map(|(_, labels)| labels.iter().cloned())
                    .collect(),
                _ => continue,
            };
            // No prerequisites, nothing to validate (and no edge, so a
            // transitioned attribute has no configuration).
            if labels.is_empty() {
                continue;
            }
            // The attribute's edge configuration, as the build loop maps the
            // dependency edges (EdgeCfg): the exec configuration, the
            // attribute's Starlark-transition configuration (N18c,
            // Self::edge_configs) or the target's; the dependency map key
            // follows the same edge (analysis::attribute_dependency_key).
            let edge_config = match &spec.declaration.cfg {
                crate::rule_declarations::Cfg::Exec(group)
                    if group
                        .as_deref()
                        .is_none_or(|group| group == crate::exec_groups::DEFAULT_EXEC_GROUP_NAME) =>
                {
                    exec_config
                }
                // A named exec group's configuration (N35,
                // Engine::group_exec_configurations); none without toolchain
                // contexts (a no-op transition).
                crate::rule_declarations::Cfg::Exec(Some(group)) => cx.engine()
                    .group_exec_configurations
                    .get(&(key.clone(), group.clone()))
                    .copied()
                    .unwrap_or(config),
                cfg if cfg.is_split() => cx.engine()
                    .edge_configs
                    .get(key)
                    .and_then(|configs| configs.get(name))
                    .map(|branches| branches[0].1)
                    .ok_or_else(|| {
                        format!(
                            "internal error: no transitioned configuration for {shown} attribute {name}"
                        )
                    })?,
                _ => config,
            };
            let prerequisites = if let Some(split) = custom.split_dependencies.get(name) {
                split
                    .prerequisites
                    .iter()
                    .map(|p| (p.label.clone(), p.config, p.map_key.clone()))
                    .collect::<Vec<_>>()
            } else {
                labels
                    .iter()
                    .map(|text| {
                        let label = cx.engine().resolve_rule_src(rule, text)?;
                        let map_key =
                            analysis::attribute_dependency_key(&label.to_string(), name, spec);
                        Ok((label, edge_config, map_key))
                    })
                    .collect::<Result<Vec<_>, String>>()?
            };
            for (dependency, edge_config, map_key) in prerequisites {
                let (chain, actual) = cx
                    .engine()
                    .alias_chain(configured, edge_config, &dependency);
                let found = match cx.target(&actual)? {
                    Target::Rule(_) => {
                        // Every prerequisite was analyzed before this point;
                        // a missing entry must never skip validation.
                        let target = targets.get(&map_key).ok_or_else(|| {
                            format!(
                                "internal error: prerequisite {map_key} of {shown} (attribute {name}) has no analyzed dependency entry"
                            )
                        })?;
                        let described = target.rule_class.as_ref().map(|class| {
                            describe_with_aliases(&chain, &actual, &format!("{class} rule"))
                        });
                        analysis::prerequisite_errors(
                            name,
                            spec,
                            target,
                            consumer,
                            described.as_deref(),
                        )
                    }
                    _ => match allowed {
                        crate::custom_rule::AllowedFileTypes::None => {
                            Self::no_files_error(cx, &chain, &actual)?
                                .into_iter()
                                .collect()
                        }
                        // A file is its single file to build, of any type.
                        crate::custom_rule::AllowedFileTypes::Any => Vec::new(),
                        crate::custom_rule::AllowedFileTypes::Extensions(_) => {
                            Self::file_type_errors(
                                cx,
                                &chain,
                                &actual,
                                spec,
                                name,
                                rule.rule_class_name(),
                            )?
                        }
                    },
                };
                for error in found {
                    errors.push(format!("{}{error}", prefix(name, spec)));
                }
            }
        }
        errors.extend(analysis::empty_attribute_errors(rule, custom));
        // Recorded by the target's first analysis pass (Self::analyze).
        // Read, not taken: a prepare ahead of its turn that is redone at
        // the turn (P3) checks again.
        errors.extend(
            cx.engine()
                .deferred_duplicates
                .get(key)
                .cloned()
                .ok_or_else(|| {
                    format!("internal error: {shown} has no recorded duplicate-label check")
                })?,
        );
        let mut seen = BTreeSet::new();
        errors.retain(|error| seen.insert(error.clone()));
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors
                .into_iter()
                .map(|error| located(rule.location.as_deref(), error))
                .collect::<Vec<_>>()
                .join("\n"))
        }
    }

    /// [`Self::target_platform`] asked for by phase 2 (an implementation
    /// or a genrule command that needs the deferred target platform). The
    /// platform's tree is analyzed into the plan phase 2 is walking, after
    /// the target being planned: a node memoized only in `configured` would
    /// later end a phase-1 edge (e.g. an alias to one of the platform's
    /// constraint values, reached by toolchain registration) at a target
    /// phase 2 never plans.
    fn deferred_target_platform(
        &mut self,
        config: ConfigId,
        configured: &mut ConfiguredNodes,
    ) -> Result<Arc<PlatformInfo>, String> {
        let Some(mut plan) = self.planning_plan.take() else {
            // Not inside phase 2's walk: there is no plan to extend.
            return self.target_platform(config, configured, &mut Vec::new());
        };
        if let Err(error) = self.eval_pass2_resolves_platform() {
            self.planning_plan = Some(plan);
            return Err(error);
        }
        let before = plan.len();
        let platform = self.target_platform(config, configured, &mut plan);
        if order_audit::enabled() && platform.is_ok() {
            order_audit::note_platform_resolved(ConfiguredTargetKey::new(
                self.configurations
                    .get(config)
                    .native
                    .target_platform()
                    .clone(),
                config,
            ));
        }
        if eval::nodes::verify_phase1::enabled() {
            // The walk's plan entries phase 2 analyzed (not phase 1's).
            self.phase2_analyzed
                .extend(plan[before..].iter().map(|(key, _)| key.clone()));
        }
        self.planning_plan = Some(plan);
        platform
    }

    /// ToolchainException.asConfiguredValueCreationException
    /// (skyframe/toolchains/ToolchainException.java:67-91) as reported by
    /// ConfiguredTargetFunction (:394-404): `While resolving toolchains for
    /// target L (CONFIG): MESSAGE` at the rule's location, after `events`
    /// (CONFIG is the native identifier, docs/PLATFORMS.md).
    fn toolchain_error(
        &self,
        rule: &Rule,
        config: ConfigId,
        events: &str,
        message: &str,
    ) -> String {
        // An aspect's own toolchain resolution: AspectFunction reports the
        // ToolchainException's message itself (AspectCreationException with
        // a LabelCause, AspectFunction.java:510-515), no target prefix.
        if self.resolving_aspect_toolchains {
            return if events.is_empty() {
                message.to_owned()
            } else {
                format!("{events}\n{message}")
            };
        }
        let id = config.to_string();
        let error = located(
            rule.location.as_deref(),
            format!(
                "While resolving toolchains for target {} ({}): {message}",
                crate::rule_declarations::canonical_form(&rule.label),
                &id[..7]
            ),
        );
        if events.is_empty() {
            error
        } else {
            format!("{events}\n{error}")
        }
    }

    /// [`Self::display_form`] for the CLI (the test summary's labels).
    pub fn display_label(&self, label: &Label) -> String {
        self.display_form(label)
    }

    /// Label.getDisplayForm with the main repository's mapping
    /// (cmdline/Label.java:511-513, RepositoryName.getDisplayForm).
    fn display_form(&self, label: &Label) -> String {
        if label.repository.is_empty() {
            return label.to_string();
        }
        // Borrowed, not copied: one lookup per call (the main mapping has
        // every module's apparent name).
        let apparent = self.repositories.mapping("").ok().and_then(|mapping| {
            mapping
                .iter()
                .find(|(_, canonical)| **canonical == label.repository)
                .map(|(apparent, _)| format!("@{apparent}"))
        });
        let repository = apparent.unwrap_or_else(|| format!("@@{}", label.repository));
        format!("{repository}//{}:{}", label.package, label.name)
    }

    /// RuleClass.AutoExecGroupsMode.DYNAMIC.isEnabled (packages/RuleClass.java:179-203)
    /// for a Starlark rule: its `_use_auto_exec_groups` attribute, else
    /// `--incompatible_auto_exec_groups`.
    fn use_auto_exec_groups(&self, rule: &Rule, config: ConfigId) -> Result<bool, String> {
        let Some(custom) = &rule.custom else {
            return Ok(false);
        };
        match custom.attrs.get("_use_auto_exec_groups") {
            None => Ok(self
                .configurations
                .get(config)
                .native
                .incompatible_auto_exec_groups),
            Some(crate::custom_rule::AttrValue::Bool(value)) => Ok(*value),
            Some(_) => Err(located(
                rule.location.as_deref(),
                "a non-boolean '_use_auto_exec_groups' attribute: Bazel 9.3 reads it as a boolean (RuleClass.AutoExecGroupsMode.isEnabled) and fails; not supported by the native profile".to_owned(),
            )),
        }
    }

    /// Starlark build settings of the command line
    /// (runtime/StarlarkOptionsParser.java, crate::starlark_options): each
    /// option name is loaded as a target pattern
    /// (BlazeOptionHandler.SkyframeExecutorTargetLoader,
    /// runtime/BlazeOptionHandler.java:371-410). `command_args` are the
    /// command's arguments (for the `Did you mean` hint); `labels` converts
    /// label values with the main repository mapping.
    pub fn starlark_options(
        &mut self,
        args: &[String],
        command_args: &[String],
        labels: &LabelParser<'_>,
        current_package: &str,
    ) -> Result<BTreeMap<Label, SettingValue>, String> {
        if args.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut loader = |name: &str| self.load_option_target(name, current_package);
        crate::starlark_options::parse(args, command_args, &mut loader, labels)
    }

    fn load_option_target(
        &mut self,
        name: &str,
        current_package: &str,
    ) -> Result<LoadedTarget, String> {
        let labels =
            if name.ends_with("/...")
                || name.ends_with(":all")
                || name.ends_with(":*")
                || name.ends_with(":all-targets")
            {
                self.select(&[name.to_owned()], current_package)?
            } else {
                // Label syntax first (LabelParser.Parts.parse, cmdline/LabelParser.java),
                // then repository visibility with Bazel's wording
                // (cmdline/RepositoryMapping.java, RepositoryName.getNameWithAt).
                crate::bazel_label::Parts::parse(name)?;
                let label = self.repositories.parse(name, "", current_package).map_err(
                    |error| match name
                        .strip_prefix('@')
                        .filter(|rest| !rest.starts_with('@'))
                        .and_then(|rest| rest.split_once("//"))
                    {
                        Some((repository, _))
                            if error.starts_with("unknown apparent repository") =>
                        {
                            format!("No repository visible as '@{repository}' from main repository")
                        }
                        _ => error,
                    },
                )?;
                self.target(&label)?;
                vec![label]
            };
        let [label] = labels.as_slice() else {
            return Err("user-defined flags must reference exactly one target".to_owned());
        };
        // Options are loaded through the target pattern phase, which reports
        // deprecated targets (BlazeOptionHandler.java:393-409).
        self.report_pattern_deprecation(label);
        Ok(match self.target(label)? {
            Target::Source(_) => LoadedTarget::NotRule(label.clone()),
            // Target.getAssociatedRule of an output file is its generating rule.
            Target::Output(..) => LoadedTarget::OtherRule(label.clone()),
            Target::Rule(rule) => {
                if let Some(info) = self.build_setting_info(&rule)? {
                    LoadedTarget::BuildSetting(info)
                } else if matches!(rule.kind, RuleKind::Native("alias")) {
                    let native = rule.native.as_ref().expect("native alias");
                    let actual = if native.configurable.contains_key("actual") {
                        None
                    } else {
                        match native.attrs.get("actual") {
                            Some(crate::custom_rule::AttrValue::Label(Some(actual))) => {
                                Some(self.resolve_rule_src(&rule, actual)?)
                            }
                            _ => None,
                        }
                    };
                    LoadedTarget::Alias {
                        label: label.clone(),
                        actual,
                    }
                } else {
                    LoadedTarget::OtherRule(label.clone())
                }
            }
        })
    }

    /// The configuration facts of the N23c `ctx` members of `rule` analyzed
    /// in `config` (crate::ctx_surface).
    fn ctx_surface(
        &self,
        rule: &Rule,
        config: ConfigId,
        output_root: &str,
        target_platform: crate::platforms::TargetPlatform,
        template_variables: Vec<Vec<(String, String)>>,
    ) -> crate::ctx_surface::CtxSurface {
        use crate::ctx_surface::FeatureSet;
        let configuration = self.configurations.get(config);
        let native = &configuration.native;
        // RuleContext.computeFeatures (analysis/RuleContext.java:268-276): the
        // package's features, then the rule's `features`, under the
        // configuration's (`--features`; `--host_features` in exec ones).
        let package = self
            .packages
            .get(&rule.label.package_id())
            .map(|package| package.args.features.clone())
            .unwrap_or_default();
        let own = rule
            .custom
            .as_ref()
            .and_then(|custom| custom.declaration.builtin.target.attrs.get("features"))
            .map(|value| match value {
                crate::custom_rule::AttrValue::Strings(features) => {
                    FeatureSet::parse(features.iter().map(String::as_str))
                }
                _ => FeatureSet::default(),
            })
            .unwrap_or_default();
        let global = FeatureSet::parse(native.features.iter().map(String::as_str));
        let features = FeatureSet::merge_with_global(&FeatureSet::merge(&package, &own), &global);
        // Package.Metadata buildFilename relative to the source root: the
        // package path and the BUILD file name of the rule's location.
        let build_file = rule
            .location
            .as_deref()
            .and_then(|location| {
                let path = location.rsplitn(3, ':').nth(2)?;
                Path::new(path).file_name()?.to_str().map(str::to_owned)
            })
            .unwrap_or_else(|| "BUILD".to_owned());
        let build_file_path = if rule.label.package.is_empty() {
            build_file
        } else {
            format!("{}/{build_file}", rule.label.package)
        };
        crate::ctx_surface::CtxSurface {
            bin_dir: output_root.to_owned(),
            compilation_mode: native.compilation_mode,
            defines: native.define.clone(),
            is_exec: native.is_exec,
            no_config: native.no_config,
            stamp: native.stamp,
            coverage_enabled: native.collect_code_coverage,
            instrumenting: native
                .collect_code_coverage
                .then(|| Arc::new(crate::coverage::Instrumenting::of(&native.instrumentation))),
            platforms: if native.platforms.is_empty() {
                vec![native.host_platform.clone()]
            } else {
                native.platforms.clone()
            },
            host_platform: native.host_platform.clone(),
            java_plugins: native.plugins.clone(),
            short_id: configuration.id.to_string()[..7].to_owned(),
            cpp: crate::custom_rule::CppConfigurationView::of(native),
            target_platform,
            template_variables,
            features,
            disabled_default_features: global.off.clone(),
            javacopts: native.javacopts.clone(),
            protocopts: native.protocopts.clone(),
            jvmopts: native.effective_jvmopts(),
            build_file_path,
            apple_sdk_versions: native.apple_sdk_versions.clone(),
            // Replaced by the analyzed target's own Context::action_env
            // (crate::analysis), the same configuration's environment.
            action_env: Arc::new(native.action_environment()),
            option_values: native.values.clone(),
        }
    }

    /// The artifacts of `label` configured in `config`.
    fn artifacts(
        &mut self,
        label: &Label,
        config: ConfigId,
        built: &KeyMap<Artifacts>,
        declared: &Declared,
    ) -> Result<Vec<Artifact>, String> {
        self.shared_artifacts(label, config, built, declared)
            .map(Arc::unwrap_or_clone)
    }

    /// [`Self::artifacts`], sharing a planned target's list.
    fn shared_artifacts(
        &mut self,
        label: &Label,
        config: ConfigId,
        built: &KeyMap<Artifacts>,
        declared: &Declared,
    ) -> Result<Artifacts, String> {
        let reads = MapReads {
            dry: Some(built),
            declared: Some(declared),
            ..MapReads::default()
        };
        Self::shared_artifacts_in(self, label, config, &reads)
    }

    /// [`Self::shared_artifacts`] over a lookup context (S2).
    fn shared_artifacts_in<C: prepare::Lookup + ?Sized>(
        cx: &mut C,
        label: &Label,
        config: ConfigId,
        reads: &dyn PlanReads,
    ) -> Result<Artifacts, String> {
        match cx.target(label)? {
            Target::Source(real) => Ok(Arc::new(vec![Artifact::new(
                real,
                label.source_exec_path(),
                None,
                label.to_string(),
                false,
                false,
            )])),
            Target::Rule(rule) => reads
                .dry(&ConfiguredTargetKey::new(rule.label.clone(), config))
                .ok_or_else(|| format!("internal analysis order error: {label}")),
            Target::Output(rule, out) => {
                // The generating rule's configuration, after its rule
                // transition (RuleTransitionApplier uses the output's
                // associated rule).
                let engine = cx.engine();
                let config = engine
                    .rule_delegations
                    .get(&ConfiguredTargetKey::new(rule.label.clone(), config))
                    .map_or(config, |owner| owner.config);
                let exec = rule
                    .label
                    .with_name(&out)?
                    .generated_exec_path(&engine.configurations.output_root(config));
                if order_audit::enabled() {
                    order_audit::note_output_file(&exec);
                }
                reads
                    .declared(config, &exec)
                    .map(|artifact| Arc::new(vec![artifact]))
                    .ok_or_else(|| format!("missing analyzed output {label}"))
            }
        }
    }

    /// Native provider collection for configured analysis, before any global
    /// action reconciliation. Filegroup's NestedSet<Artifact> distinguishes
    /// owner/kind identities even when their execution paths coincide. Repeated
    /// aliases/forwarded Files deduplicate, in first-occurrence order.
    ///
    /// This is intentionally not `inputs`: cquery skips global action conflicts
    /// and has no producers to normalize by. No location/path vectors, action
    /// inputs, fingerprints or execution trees are needed here.
    fn inputs(
        &mut self,
        rule: &Rule,
        config: ConfigId,
        built: &KeyMap<Artifacts>,
        declared: &Declared,
    ) -> Result<ResolvedInputs, String> {
        let reads = MapReads {
            dry: Some(built),
            declared: Some(declared),
            ..MapReads::default()
        };
        Self::inputs_in(self, &reads, rule, config)
    }

    /// TargetPatternPhaseFunction.maybeReportDeprecation
    /// (skyframe/TargetPatternPhaseFunction.java:255-275): a loaded rule whose
    /// `deprecation` is explicitly specified (package defaults excluded, ""
    /// included) warns at its location.
    fn report_pattern_deprecation(&mut self, label: &Label) {
        if let Ok(Target::Rule(rule)) = self.target(label) {
            let explicit = rule
                .native
                .as_ref()
                .and_then(|native| native.string("deprecation"))
                .or_else(|| {
                    rule.custom
                        .as_ref()
                        .and_then(|custom| custom.declaration.builtin.target.string("deprecation"))
                });
            if let Some(message) = explicit {
                self.warnings.push(located(
                    rule.location.as_deref(),
                    format!(
                        "target '{}' is deprecated: {message}",
                        crate::rule_declarations::canonical_form(&rule.label)
                    ),
                ));
            }
        }
    }

    pub fn build(&mut self, labels: &[Label], cache: &Path) -> Result<BuildSummary, String> {
        self.build_with_jobs(labels, cache, 1)
    }

    pub fn build_with_jobs(
        &mut self,
        labels: &[Label],
        cache: &Path,
        jobs: usize,
    ) -> Result<BuildSummary, String> {
        self.build_with_options(labels, cache, jobs, None)
    }

    /// `build_with_jobs` plus the native-only `--native-action-dump=<file>`
    /// diagnostic: after planning, every action of the build is appended to
    /// the file as one JSON object (id, mnemonic, argv, environment, inputs,
    /// outputs, execution requirements) before execution (a native
    /// introspection facility; Bazel has no equivalent option — aquery is
    /// the genuine surface, docs/CC_ACTIONS.md).
    ///
    /// The library path of `build`, the CLI's pipeline (L2-W4): plan the
    /// request ([`Self::plan_request`]), hand it over
    /// (crate::snapshot::codec::hand_over) and execute it
    /// (crate::request::execute). The analysis warnings and errors stay in
    /// the engine ([`Self::take_warnings`], [`Self::take_errors`]).
    pub fn build_with_options(
        &mut self,
        labels: &[Label],
        cache: &Path,
        jobs: usize,
        action_dump: Option<&Path>,
    ) -> Result<BuildSummary, String> {
        if jobs == 0 {
            return Err("jobs must be greater than zero".into());
        }
        let request = self.plan_request(RequestSpec::build(labels))?;
        let mut request = crate::snapshot::codec::hand_over(request)?;
        let diagnostics = request.take_diagnostics();
        self.warnings.extend(diagnostics.warnings);
        self.errors.extend(diagnostics.errors);
        let status = self.take_workspace_status();
        crate::request::execute(
            request,
            crate::request::StatusSource::Planned(status),
            &crate::request::ExecuteOptions {
                cache,
                jobs,
                action_dump,
            },
        )
        .map(|executed| executed.summary)
    }

    /// Plan one build, test or run request (L2-W4, PLAN-L2 §1d): analysis
    /// and action planning ([`Self::plan_build`]), then everything execution
    /// and reporting read, as plain data (crate::request::PlannedRequest):
    /// the reachable actions in plan order with the workspace status
    /// placeholders, the reported artifacts, the run plans of `spec.runs`
    /// with their configurations' summaries, and the analysis warnings and
    /// errors (moved out of the engine). The snapshot blockers are decided
    /// here, on the plan: a build-info callback or a `map_each` of an action
    /// the plan pruned does not block (the record mode's eligibility,
    /// crate::observed_fs::settle_plan_taints). Marks `plan.end` (which
    /// closes the recording window) when planning succeeded.
    pub fn plan_request(&mut self, spec: RequestSpec<'_>) -> Result<PlannedRequest, String> {
        self.run_requests = spec.runs.iter().cloned().collect();
        self.run_trees = spec.trees;
        self.run_plans.clear();
        let planned = self.plan_build(spec.build);
        // The planning tail's parts (docs/EVALUATOR.md): the top-level
        // artifacts and the reachable plan are built.
        crate::perf_mark("plan.built");
        self.run_requests.clear();
        self.run_trees = true;
        let (nodes, requested, aspect_reports, results) = planned?;
        let plans = std::mem::take(&mut self.run_plans);
        // --keep_going: a `test` request runs only the tests that analyzed
        // (a test whose analysis failed is not one of its tests, genuine
        // capture tests/fixtures/keep_going).
        let keep_going = self.keep_going_plan.take();
        let mut command = spec.command;
        if let (Some(plan), crate::request::RequestCommand::Test { build, tests }) =
            (&keep_going, &mut command)
            && !plan.failed.is_empty()
        {
            let failed: HashSet<&Label> = plan.failed.iter().map(|(label, _)| label).collect();
            build.retain(|label| !failed.contains(label));
            tests.retain(|test| !failed.contains(&test.label));
        }
        if let crate::request::RequestCommand::Test { tests, .. } = &mut command {
            for test in tests {
                if self.skipped_incompatible.contains(&test.label) {
                    continue;
                }
                // Incompatible tests never instantiate TestProvider or validate
                // shard counts. Compatible tests still undergo the normal check.
                let (info, location) = self
                    .test_rule_info(&test.label)?
                    .ok_or_else(|| format!("internal error: {} is not a test rule", test.label))?;
                test.info = info;
                test.location = location;
            }
        }
        let test_count = match &command {
            crate::request::RequestCommand::Test { tests, .. } => Some(tests.len()),
            _ => None,
        };
        let produced = |artifact: &Artifact| crate::request::Produced {
            real: artifact.real.to_path_buf(),
            producer: artifact
                .producer
                .as_ref()
                .map(|(id, index)| (id.to_string(), *index)),
        };
        // What the run targets read from their configurations, once per
        // configuration (every run plan's is the top-level one today).
        let mut configurations: Vec<crate::request::ConfigurationSummary> = Vec::new();
        let mut configuration_index: BTreeMap<ConfigId, usize> = BTreeMap::new();
        let mut runs = Vec::new();
        for (label, plan) in plans {
            if plan.executable.is_some() {
                let configuration = self.run_configuration(
                    plan.config,
                    &mut configurations,
                    &mut configuration_index,
                );
                runs.push((label, plan, configuration));
            }
        }
        // (Thousands of plans with their runfiles entries: in chunks on
        // threads, in order.)
        let run_plans: Vec<(Label, crate::request::PlannedRun)> = {
            let threads = std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1)
                .clamp(1, 8);
            let chunk = runs.len().div_ceil(threads).max(64);
            let mut chunks = Vec::new();
            while !runs.is_empty() {
                let rest = runs.split_off(chunk.min(runs.len()));
                chunks.push(std::mem::replace(&mut runs, rest));
            }
            std::thread::scope(|scope| {
                let handles: Vec<_> = chunks
                    .into_iter()
                    .map(|chunk| {
                        scope.spawn(move || {
                            chunk
                                .into_iter()
                                .filter_map(|(label, plan, configuration)| {
                                    Some((label, planned_run(plan, configuration)?))
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|handle| handle.join().expect("planned_run panicked"))
                    .collect()
            })
        };
        // The build-info actions the plan kept (it prunes unreachable ones).
        let build_info = if self.build_info_actions.is_empty() {
            Vec::new()
        } else {
            let planned_ids: crate::fast_hash::FxHashSet<&str> =
                nodes.iter().map(|node| node.action.id.as_str()).collect();
            std::mem::take(&mut self.build_info_actions)
                .into_iter()
                .filter(|id| planned_ids.contains(id.as_str()))
                .collect()
        };
        let bep = self.bep_plan(&requested);
        let request = PlannedRequest {
            command,
            skipped: self.skipped_incompatible.iter().cloned().collect(),
            keep_going,
            execute: self.execute_build,
            requested: requested
                .iter()
                .map(|(key, artifact)| (key.label.clone(), produced(artifact)))
                .collect(),
            aspect_reports: aspect_reports
                .iter()
                .map(|(aspect, label, artifacts)| {
                    (
                        aspect.clone(),
                        label.clone(),
                        artifacts.iter().map(produced).collect(),
                    )
                })
                .collect(),
            nodes,
            results: results
                .iter()
                .map(|(label, artifacts)| (label.clone(), artifacts.iter().map(produced).collect()))
                .collect(),
            run_plans,
            configurations,
            warnings: std::mem::take(&mut self.warnings),
            errors: std::mem::take(&mut self.errors),
            build_info,
            bep,
        };
        // The link policy's canonical forms, once (W6R).
        self.repositories.record_link_anchors();
        // Portable descriptions of the deferred `map_each` functions, while
        // the analysis snapshot records (crate::snapshot::mapper): checked
        // ones do not block the save.
        if self.repositories.records_for_replay() {
            let settled = crate::snapshot::mapper::settle(&request, &self.repositories);
            crate::snapshot::mapper::report_settled(&settled);
        }
        crate::observed_fs::settle_plan_taints(
            request
                .blockers()
                .into_iter()
                .map(|blocker| (blocker.taint, blocker.detail)),
        );
        // The analysis warnings, as Bazel reports them while it analyzes:
        // before `INFO: Analyzed …` (in the window an analysis snapshot hit
        // replays; crate::main prints only the errors after execution).
        for warning in &request.warnings {
            crate::note!("WARNING: {}", crate::location_printer::located(warning));
        }
        crate::progress::analysis_report(spec.build, test_count);
        if self.tracking() {
            // (On a thread of its own: the save's INDEX encoding waits for
            // it; `BAZEL_RS_EVAL_SYNC_INDEX=1` makes it here, as before.)
            // snapshot-unrecorded: a diagnostics switch; the index is the same either way.
            if std::env::var_os("BAZEL_RS_EVAL_SYNC_INDEX").is_some() {
                let index = self.incremental_index(spec.build);
                debug_dump_index(index.as_ref());
                crate::snapshot::incremental::set_planned_index(index);
            } else {
                let pending = self.incremental_index_later(spec.build).map(|handle| {
                    crate::snapshot::incremental::PlannedIndex::Pending(std::thread::spawn(
                        move || {
                            let index = match handle.join() {
                                Ok(index) => index,
                                Err(panic) => std::panic::resume_unwind(panic),
                            };
                            debug_dump_index(index.as_ref());
                            index
                        },
                    ))
                });
                crate::snapshot::incremental::set_planned(pending);
            }
        }
        if self.derive_recording {
            let coverage = self.derive_coverage(&request, spec.build, spec.trees);
            crate::snapshot::derive::set_planned(coverage);
        }
        // BAZEL_RS_SNAPSHOT_INDEX_DUMP: the index made by now (its dump
        // written also when no save takes it).
        // snapshot-unrecorded: a hidden diagnostics dump of the index being saved; it changes nothing the analysis computes.
        if std::env::var_os("BAZEL_RS_SNAPSHOT_INDEX_DUMP").is_some()
            && let Some(pending) = crate::snapshot::incremental::take_planned()
        {
            crate::snapshot::incremental::set_planned_index(pending.wait());
        }
        crate::perf_mark("plan.end");
        Ok(request)
    }

    /// What a later request of a subset of `request`'s targets reuses
    /// (crate::snapshot::derive): `None` for a request it cannot serve
    /// (top-level aspects, skipped targets, analysis errors).
    fn derive_coverage(
        &mut self,
        request: &PlannedRequest,
        labels: &[Label],
        trees: bool,
    ) -> Option<crate::snapshot::derive::Coverage> {
        let roots = self.derive_roots.take()?;
        if !request.aspect_reports.is_empty()
            || !request.skipped.is_empty()
            || !request.errors.is_empty()
            || request.keep_going.as_ref().is_some_and(|plan| {
                !plan.incompatible.is_empty()
                    || !plan.errors.is_empty()
                    || !plan.failed.is_empty()
                    || !plan.input_errors.is_empty()
                    || !plan.unbuilt.is_empty()
            })
        {
            return None;
        }
        if matches!(request.command, crate::request::RequestCommand::Run { .. }) {
            return None;
        }
        // An executing build may derive from a `--nobuild` plan only where
        // no action it needs reads the workspace status (no producer there)
        // or a source directory (never traversed there): the roots reaching
        // such an action.
        let mut tainted: HashMap<&str, bool> = HashMap::new();
        if !request.execute {
            let by_id: HashMap<&str, &crate::scheduler::PlannedAction> = request
                .nodes
                .iter()
                .map(|node| (node.action.id.as_str(), node))
                .collect();
            let checked = self.source_directories_checked;
            let status = memchr::memmem::Finder::new(b"-status.txt");
            let reads = |node: &crate::scheduler::PlannedAction| {
                (!checked && !node.action.extra.source_directories.is_empty())
                    || node.inputs().any(|(_, exec)| {
                        // (A path equal to a status file by components
                        // holds its name's bytes: most inputs are ruled
                        // out without parsing their components.)
                        status.find(exec.as_os_str().as_encoded_bytes()).is_some()
                            && (exec == Path::new("bazel-out/stable-status.txt")
                                || exec == Path::new("bazel-out/volatile-status.txt"))
                    })
            };
            // Whether a node reads one, or depends on a node that does
            // (memoized, iteratively: plans are deep).
            for node in &request.nodes {
                let mut stack = vec![(node.action.id.as_str(), false)];
                while let Some((id, expanded)) = stack.pop() {
                    if tainted.contains_key(id) {
                        continue;
                    }
                    let Some(node) = by_id.get(id) else {
                        tainted.insert(id, false);
                        continue;
                    };
                    if expanded {
                        let bad = reads(node)
                            || node.all_dependencies().any(|dependency| {
                                tainted
                                    .get(dependency.action_id.as_str())
                                    .copied()
                                    .unwrap_or(false)
                            });
                        tainted.insert(id, bad);
                    } else {
                        stack.push((id, true));
                        for dependency in node.all_dependencies() {
                            if !tainted.contains_key(dependency.action_id.as_str()) {
                                stack.push((dependency.action_id.as_str(), false));
                            }
                        }
                    }
                }
            }
        }
        let unexecutable = |ids: &BTreeSet<String>| {
            ids.iter()
                .filter(|id| tainted.get(id.as_str()).copied().unwrap_or(false))
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut coverage = crate::snapshot::derive::Coverage {
            execute: request.execute,
            source_directories_checked: !request.execute && self.source_directories_checked,
            ..Default::default()
        };
        // The requested labels in request order.
        for label in labels {
            let ids = roots.build.get(label)?;
            coverage.unexecutable.extend(unexecutable(ids));
            coverage
                .targets
                .push((label.clone(), ids.iter().cloned().collect()));
        }
        for ids in roots.run.values() {
            coverage.unexecutable.extend(unexecutable(ids));
        }
        // The tests the request runs.
        if let crate::request::RequestCommand::Test { tests, .. } = &request.command {
            for test in tests {
                let Some(ids) = roots.run.get(&test.label) else {
                    continue;
                };
                if !request
                    .run_plans
                    .iter()
                    .any(|(label, _)| *label == test.label)
                {
                    continue;
                }
                coverage.runs.push(crate::snapshot::derive::Run {
                    test: test.clone(),
                    roots: ids.iter().cloned().collect(),
                    trees,
                    side: None,
                });
            }
        }
        // The test rules it only built, planned on the side.
        let mut configuration_index = BTreeMap::new();
        for (label, plan) in roots.side {
            let Some(ids) = roots.run.get(&label) else {
                continue;
            };
            let Ok(Some((info, location))) = self.test_rule_info(&label) else {
                continue;
            };
            let mut plan = plan;
            plan.completion = ids.iter().cloned().collect();
            if plan.executable.is_none() {
                continue;
            }
            let configuration = self.run_configuration(
                plan.config,
                &mut coverage.configurations,
                &mut configuration_index,
            );
            let Some(run) = planned_run(plan, configuration) else {
                continue;
            };
            coverage.runs.push(crate::snapshot::derive::Run {
                test: crate::request::PlannedTest {
                    label: label.clone(),
                    display: self.display_form(&label),
                    info,
                    location,
                },
                roots: ids.iter().cloned().collect(),
                trees: false,
                side: Some(run),
            });
        }
        Some(coverage)
    }

    /// A run plan with its artifacts resolved ([`Self::plan_request`]), its
    /// configuration's summary added to `configurations` once; `None` for a
    /// plan without an executable (it runs nothing).
    /// The index of `config`'s summary among a request's configurations
    /// (added at its first run plan).
    fn run_configuration(
        &self,
        config: ConfigId,
        configurations: &mut Vec<crate::request::ConfigurationSummary>,
        configuration_index: &mut BTreeMap<ConfigId, usize>,
    ) -> usize {
        match configuration_index.get(&config) {
            Some(index) => *index,
            None => {
                let native = &self.configurations.get(config).native;
                configurations.push(crate::request::ConfigurationSummary {
                    mnemonic: self.configurations.mnemonic(config).to_owned(),
                    action_env: native.action_environment(),
                    test_env: native.test_environment(),
                });
                configuration_index.insert(config, configurations.len() - 1);
                configurations.len() - 1
            }
        }
    }
}

/// A run plan as the planned request holds it (its configuration's index
/// [`Engine::run_configuration`]); `None` without an executable.
fn planned_run(plan: RunPlan, configuration: usize) -> Option<crate::request::PlannedRun> {
    let produced = |artifact: &Artifact| crate::request::Produced {
        real: artifact.real.to_path_buf(),
        producer: artifact
            .producer
            .as_ref()
            .map(|(id, index)| (id.to_string(), *index)),
    };
    let executable = plan.executable.as_ref()?;
    Some(crate::request::PlannedRun {
        executable: produced(executable),
        executable_exec: executable.exec.to_path_buf(),
        executable_short_path: executable.file.short_path.clone(),
        tree: plan.tree.as_ref().map(|tree| {
            (
                produced(tree),
                crate::request::PlannedPath(tree.exec.to_path_buf()),
            )
        }),
        entries: plan.entries.as_ref().map(|entries| {
            entries
                .iter()
                .map(|(path, artifact)| (path.to_string(), artifact.as_ref().map(produced)))
                .collect()
        }),
        settings: plan.settings,
        configuration,
        completion: plan.completion,
        coverage: plan.coverage.as_ref().map(|(coverage, inputs)| {
            crate::request::PlannedCoverage {
                script: coverage
                    .script
                    .as_ref()
                    .map(|file| file.path.clone())
                    .unwrap_or_default(),
                inputs: inputs
                    .iter()
                    .map(|(exec, artifact)| (exec.clone(), produced(artifact)))
                    .collect(),
                manifest_exec: coverage.manifest_exec.clone(),
                manifest: coverage.manifest.clone(),
                env: coverage.env.clone(),
                reported: coverage.reported.clone(),
                native_merger: coverage.native_merger,
                baselines: plan
                    .baselines
                    .iter()
                    .map(|(exec, artifact)| (exec.clone(), produced(artifact)))
                    .collect(),
            }
        }),
    })
}

impl Engine {
    /// The build event plan (crate::bep::plan, docs/BEP.md) of the last
    /// planned build: each requested target's TargetConfigured data, its
    /// reported output groups (indices into `requested`) and the
    /// configurations named. The first configuration is the top-level one
    /// as requested (with the test options; BuildConfigurationEvent of the
    /// analysis), a non-test target's the trimmed one
    /// (TestTrimmingTransition).
    fn bep_plan(
        &mut self,
        requested: &[(ConfiguredTargetKey, Artifact)],
    ) -> crate::bep::plan::BepPlan {
        use crate::bep::plan::{BepConfiguration, BepPlan, BepTarget};
        let mut groups = std::mem::take(&mut self.bep_groups);
        groups.extend(
            self.skipped_incompatible
                .iter()
                .chain(self.incompatible_errors.keys())
                .map(|label| (label.clone(), String::new(), 0, 0)),
        );
        let top = self.configurations.top();
        let configuration = |engine: &Self, id: String| {
            let native = &engine.configurations.get(top).native;
            let mnemonic = engine.configurations.mnemonic(top).to_owned();
            let cpu = native
                .cpu
                .clone()
                .unwrap_or_else(|| crate::configuration::host_cpu().to_owned());
            BepConfiguration {
                id,
                platform_name: cpu.clone(),
                make_variables: vec![
                    ("TARGET_CPU".to_owned(), std::env::consts::ARCH.to_owned()),
                    (
                        "COMPILATION_MODE".to_owned(),
                        native.compilation_mode.to_owned(),
                    ),
                    (
                        "BINDIR".to_owned(),
                        crate::config_registry::output_root(&mnemonic),
                    ),
                    (
                        "GENDIR".to_owned(),
                        crate::config_registry::output_root(&mnemonic),
                    ),
                ],
                cpu,
                mnemonic,
                is_tool: native.is_exec,
            }
        };
        let untrimmed = self
            .configurations
            .top_configuration()
            .untrimmed_id()
            .to_string();
        let mut configurations = vec![configuration(self, untrimmed.clone())];
        let mut targets: Vec<BepTarget> = Vec::new();
        let mut index: HashMap<Label, usize> = HashMap::new();
        for (label, group, start, end) in groups {
            let position = match index.get(&label) {
                Some(position) => *position,
                None => {
                    // The configuration it was analyzed in, after a rule
                    // transition (ConfiguredTarget.getConfigurationKey; a
                    // source file has none).
                    let output_mnemonic = match self.target(&label) {
                        Ok(Target::Rule(_) | Target::Output(..)) => self
                            .output_group_key(&label, top)
                            .ok()
                            .map(|key| self.configurations.mnemonic(key.config).to_owned()),
                        _ => None,
                    };
                    let (kind, tags, completion_tags, test) = match self.target(&label) {
                        Ok(Target::Rule(rule)) => {
                            let kind = format!("{} rule", rule.rule_class_name());
                            let tags = rule.tags().to_vec();
                            match test_rule_properties(&rule) {
                                Some(info) => (
                                    kind,
                                    tags,
                                    info.rule_tags().into_iter().collect(),
                                    Some((
                                        info.size.name().to_ascii_uppercase(),
                                        info.timeout.seconds(),
                                    )),
                                ),
                                None => (kind, tags.clone(), tags, None),
                            }
                        }
                        Ok(Target::Output(..)) => {
                            ("generated file".to_owned(), Vec::new(), Vec::new(), None)
                        }
                        _ => ("source file".to_owned(), Vec::new(), Vec::new(), None),
                    };
                    // A test target keeps the test options; any other is
                    // trimmed (the modelled top-level configuration).
                    let configuration_index = if test.is_some() {
                        0
                    } else {
                        if configurations.len() == 1 {
                            configurations.push(configuration(self, top.to_string()));
                        }
                        1
                    };
                    targets.push(BepTarget {
                        compatibility: if self.skipped_incompatible.contains(&label) {
                            crate::bep::plan::Compatibility::Skipped
                        } else if self.incompatible_errors.contains_key(&label) {
                            crate::bep::plan::Compatibility::Rejected
                        } else {
                            Default::default()
                        },
                        label: crate::test_runner::label_print(&label),
                        kind,
                        tags,
                        completion_tags,
                        test,
                        configuration: configuration_index,
                        output_mnemonic,
                        groups: Vec::new(),
                    });
                    index.insert(label.clone(), targets.len() - 1);
                    targets.len() - 1
                }
            };
            let files: Vec<usize> = (start..end.min(requested.len())).collect();
            if !files.is_empty() || group == crate::output_group_info::DEFAULT {
                targets[position].groups.push((group, files));
            }
        }
        BepPlan {
            configurations,
            targets,
        }
    }

    /// Record the canonical forms the link policy took unrecorded (W6R,
    /// crate::repository::RepositorySet::record_link_anchors): at the end
    /// of planning, inside the analysis snapshot's recording window — for
    /// build, test and run [`Self::plan_request`] does; `query` (whose
    /// planning is its loading) before its window closes.
    pub fn record_link_anchors(&self) {
        self.repositories.record_link_anchors();
    }

    /// The top-level configuration's output directory mnemonic
    /// (`k8-fastbuild`).
    pub fn top_mnemonic(&self) -> String {
        self.configurations
            .mnemonic(self.configurations.top())
            .to_owned()
    }

    /// The workspace status the last planned request computed, taken: its
    /// finalize expands the status placeholders with it
    /// (crate::request::StatusSource::Planned). `None` when planning
    /// computed none (no placeholder then).
    pub fn take_workspace_status(
        &mut self,
    ) -> Option<crate::workspace_status::ComputedWorkspaceStatus> {
        std::mem::take(&mut self.workspace_status_once).into_inner()
    }

    /// The REAPI platform inputs of `rule`'s spawns in `config`
    /// (PlatformUtils.getPlatformProto, analysis/platform/PlatformUtils.java;
    /// crate::remote_execution::SpawnPlatform): the spawn's combined exec
    /// properties — its exec group's (N35, crate::exec_groups::ActionExecution)
    /// or, for a rule without an execution table (genrule), its execution
    /// platform's default-group properties under the target's
    /// `exec_properties` (`target_properties`: an aspect's spawn has none of
    /// its base target's, ConfiguredTargetFactory.createAspect) — and the
    /// execution platform's own `exec_properties` and
    /// `remote_execution_properties`. `Err` names why they are unknown: an
    /// execution platform analysis did not resolve (N41), whose spawns then
    /// never use the remote cache or remote execution.
    fn remote_platform(
        &self,
        rule: &Rule,
        config: ConfigId,
        execution: Option<&crate::exec_groups::ActionExecution>,
        target_properties: bool,
    ) -> Result<crate::remote_execution::SpawnPlatform, String> {
        let host = &self.configurations.get(config).native.host_platform;
        let label = execution.map_or(host, |execution| &execution.platform);
        let known = execution.and_then(|execution| execution.platform_properties.as_deref());
        let (exec_properties, remote_execution_properties) = if *label
            == crate::configuration::default_host_platform()
        {
            (Vec::new(), String::new())
        } else if let Some((exec_properties, remote_execution_properties)) = known {
            // The resolved execution platform's PlatformInfo (an aliased
            // platform, such as Bazel 9's @platforms//host, is analyzed as a
            // dependency and never enters `self.platforms`).
            (exec_properties.clone(), remote_execution_properties.clone())
        } else {
            match self
                .platforms
                .get(&ConfiguredTargetKey::new(label.clone(), config))
            {
                Some(Ok(info)) => (
                    info.exec_properties.clone(),
                    info.remote_execution_properties.clone(),
                ),
                _ => {
                    return Err(format!(
                        "actions whose execution platform {label} has or may have exec_properties/remote_execution_properties (not resolved by the native analysis)"
                    ));
                }
            }
        };
        let combined = match execution {
            Some(execution) => execution.properties.clone(),
            None => {
                let attrs = match (&rule.native, &rule.custom) {
                    (Some(native), _) => Some(&native.attrs),
                    (None, Some(custom)) => Some(&custom.declaration.builtin.target.attrs),
                    _ => None,
                };
                let raw = match attrs.and_then(|attrs| attrs.get("exec_properties")) {
                    Some(crate::custom_rule::AttrValue::StringDict(entries))
                        if target_properties =>
                    {
                        entries.clone()
                    }
                    Some(crate::custom_rule::AttrValue::StringDict(_)) | None => Vec::new(),
                    Some(_) => {
                        return Err(format!(
                            "actions of {} (a configurable exec_properties value)",
                            rule.label
                        ));
                    }
                };
                let group = crate::exec_groups::GroupPlatform {
                    name: crate::exec_groups::DEFAULT_EXEC_GROUP_NAME,
                    platform_properties: &exec_properties,
                };
                crate::exec_groups::combined_exec_properties(
                    Some(std::slice::from_ref(&group)),
                    &raw,
                    &self.display_form(&rule.label),
                )
                .map_err(|error| format!("actions of {}: {error}", rule.label))?
                .into_iter()
                .find(|(name, _)| name == crate::exec_groups::DEFAULT_EXEC_GROUP_NAME)
                .map(|(_, properties)| properties)
                .unwrap_or_default()
            }
        };
        Ok(crate::remote_execution::SpawnPlatform {
            combined,
            label: self.display_form(label),
            exec_properties,
            remote_execution_properties,
        })
    }

    /// [`Self::remote_platform`] applied to a spawn: the platform, or the
    /// reason that keeps it off the remote cache and remote execution.
    fn set_remote_platform(
        &self,
        action: &mut Action,
        rule: &Rule,
        config: ConfigId,
        execution: Option<&crate::exec_groups::ActionExecution>,
        target_properties: bool,
    ) {
        match self.remote_platform(rule, config, execution, target_properties) {
            Ok(platform) => {
                action.remote_platform = platform;
                action.remote_unsupported = None;
            }
            Err(reason) => action.remote_unsupported = Some(reason),
        }
    }

    /// The repositories of the packages dependency `label` transitively
    /// depends on, over [`PlanReads`].
    fn dependency_repositories_in(
        &self,
        reads: &dyn PlanReads,
        label: Label,
        config: Option<ConfigId>,
    ) -> BTreeSet<String> {
        let own = BTreeSet::from([label.repository.to_string()]);
        let Some(config) = config else {
            return own;
        };
        // An output file's configured target carries its generating rule's
        // transitive packages (OutputFileConfiguredTarget: ConfiguredTargetFunction
        // looks the generating rule up with the same TransitiveDependencyState;
        // B6 in docs/OSS_CORPUS.md).
        let label = match self.generated.get(&label) {
            Some((owner, _)) => owner.clone(),
            None => label,
        };
        let key = ConfiguredTargetKey::new(label, config);
        let key = self.rule_delegations.get(&key).cloned().unwrap_or(key);
        reads
            .repositories(&key)
            .map(|known| (*known).clone())
            .unwrap_or(own)
    }

    /// [`Self::dependency_repositories_in`] of a toolchain dependency keyed
    /// by an execution platform (B13c): its rule's own key, delegated by a
    /// rule transition.
    fn toolchain_dependency_repositories_in(
        &self,
        reads: &dyn PlanReads,
        dependency: &ConfiguredTargetKey,
    ) -> BTreeSet<String> {
        let label = match self.generated.get(&dependency.label) {
            Some((owner, _)) => owner.clone(),
            None => dependency.label.clone(),
        };
        let key =
            ConfiguredTargetKey::toolchain(label, dependency.config, dependency.exec_platform);
        let key = self.rule_delegations.get(&key).cloned().unwrap_or(key);
        reads.repositories(&key).map_or_else(
            || BTreeSet::from([dependency.label.repository.to_string()]),
            |known| (*known).clone(),
        )
    }

    /// The keys of the toolchain dependencies of the configured target
    /// `key` (B13c: each implementation under its toolchain key), the
    /// default context's first, then each exec group's, in resolution
    /// order (duplicates kept).
    fn toolchain_dependency_keys(&self, key: &ConfiguredTargetKey) -> Vec<ConfiguredTargetKey> {
        let mut keys = Vec::new();
        let groups = self.exec_group_contexts.get(key);
        for context in std::iter::once(self.toolchain_contexts.get(key).map(Arc::as_ref))
            .flatten()
            .chain(groups.iter().flat_map(|groups| {
                groups
                    .groups
                    .iter()
                    .filter_map(|group| group.context.as_ref())
            }))
        {
            for (_, implementation) in &context.resolved {
                keys.push(context.implementation_key(implementation.clone(), key.config));
            }
        }
        keys
    }

    /// The configuration `key`'s configured target was analyzed under: a
    /// rule transition's delegated (post-transition) configuration
    /// (TargetAndConfigurationProducer.delegateTo, :244-251, returns the
    /// TRANSITIONED key's ConfiguredTargetValue), else `config` itself.
    /// Edges whose pre-transition configurations converge on one
    /// transitioned configuration must see one configured target.
    fn delegated_config(&self, key: &ConfiguredTargetKey, config: ConfigId) -> ConfigId {
        self.rule_delegations
            .get(key)
            .map_or(config, |owner| owner.config)
    }

    /// The configured key whose OutputGroupInfo serves requested target
    /// `label` in `config`: an output file's generating rule
    /// (OutputFileConfiguredTarget delegates its `_validation` group,
    /// OutputFileConfiguredTarget.java:109-118, in the generating rule's
    /// transitioned configuration, Self::artifacts), else the owner of a
    /// rule transition's delegation, else the target itself.
    fn output_group_key(
        &mut self,
        label: &Label,
        config: ConfigId,
    ) -> Result<ConfiguredTargetKey, String> {
        let key = ConfiguredTargetKey::new(label.clone(), config);
        if let Target::Output(rule, _) = self.target(label)?.to_owned() {
            let owner = ConfiguredTargetKey::new(rule.label.clone(), config);
            return Ok(self.rule_delegations.get(&owner).cloned().unwrap_or(owner));
        }
        Ok(self.rule_delegations.get(&key).cloned().unwrap_or(key))
    }

    /// The `_validation` set of the configured target `key` as planned: a
    /// Starlark rule's merged OutputGroupInfo group (an alias's forwarded
    /// copy; the requested key of a rule transition resolves to its
    /// owner's), or a native rule's propagated memo — the set itself, never
    /// its files (W1c), as the stable-order set a consumer shares
    /// (crate::output_group_info::shared_validation); `None` when empty.
    /// The OutputGroupInfo every other target collected from this one
    /// (RuleConfiguredTargetBuilder.collectTransitiveValidationOutputGroups).
    fn planned_validation(
        &self,
        custom_providers: &KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>,
        validation: &BTreeMap<ConfiguredTargetKey, crate::starlark_types::Depset>,
        key: &ConfiguredTargetKey,
    ) -> Option<crate::starlark_types::Depset> {
        let reads = MapReads {
            custom_providers: Some(custom_providers),
            validation: Some(validation),
            ..MapReads::default()
        };
        self.planned_validation_in(&reads, key)
    }

    /// [`Self::planned_validation`] over [`PlanReads`].
    fn planned_validation_in(
        &self,
        reads: &dyn PlanReads,
        key: &ConfiguredTargetKey,
    ) -> Option<crate::starlark_types::Depset> {
        let key = self.rule_delegations.get(key).unwrap_or(key);
        if let Some(set) = reads.validation(key) {
            return Some(set);
        }
        reads
            .provider(key, crate::output_group_info::PROVIDER_ID)
            .and_then(|info| {
                crate::output_group_info::validation(info.value())
                    .map(crate::output_group_info::shared_validation)
            })
    }

    /// The Files of configured target `key`'s output group `group`
    /// (TopLevelArtifactHelper.getAllArtifactsToBuild's
    /// outputGroupInfo.getOutputGroup, :217-220): a Starlark rule's returned
    /// groups; a native rule has none beyond its hidden and validation
    /// groups; the default group is the target's files to build, read by
    /// the caller.
    fn planned_output_group(
        &self,
        custom_providers: &KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>,
        validation: &BTreeMap<ConfiguredTargetKey, crate::starlark_types::Depset>,
        key: &ConfiguredTargetKey,
        group: &str,
    ) -> Vec<crate::starlark_types::File> {
        if group == crate::output_group_info::VALIDATION {
            return self
                .planned_validation(custom_providers, validation, key)
                .map(|set| crate::output_group_info::depset_files(&set))
                .unwrap_or_default();
        }
        let key = self.rule_delegations.get(key).unwrap_or(key);
        custom_providers
            .get(key)
            .and_then(|providers| providers.get(crate::output_group_info::PROVIDER_ID))
            .and_then(|info| crate::output_group_info::groups(info.value()))
            .and_then(|groups| {
                groups
                    .iter()
                    .find(|(name, _)| name == group)
                    .map(|(_, depset)| {
                        depset
                            .flatten()
                            .into_iter()
                            .filter_map(|item| match item {
                                crate::starlark_types::Item::File(file) => Some(file.clone()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                    })
            })
            .unwrap_or_default()
    }

    /// Phase-1 prefetch: a toolchain compatible with the build's target
    /// platform and its host execution platform (the resolution of a rule
    /// without execution constraints of its own; target settings are not
    /// checked) has its implementation queued once the toolchain is
    /// analyzed during registration — long before the first rule that
    /// resolves it analyzes the implementation.
    fn prefetch_compatible_toolchain(&mut self, declared: &DeclaredToolchainInfo) {
        let Some((target, host)) = &self.prefetch_platforms else {
            return;
        };
        if !crate::toolchains::compatible(declared, target, host)
            || !self.prefetch_followed.insert(declared.resolved.clone())
        {
            return;
        }
        if let Some(prefetch) = &self.prefetch {
            prefetch.submit_targets(
                [(
                    declared.resolved.package_id(),
                    Some(declared.resolved.name.to_string()),
                )],
                1,
                false,
            );
        }
    }

    /// Phase-1 prefetch (crate::prefetch) of the registered toolchain
    /// packages: each pattern's package, in registration order, at the
    /// front of the queue — they are what `expand_toolchain_patterns`
    /// loads next. `/...` patterns are left to the sequential expansion
    /// (their package discovery needs the repository root), and nothing
    /// after a pattern the expansion rejects is queued. The labels resolve
    /// under the no-demand guard: a hint never prepares a repository.
    fn prefetch_toolchain_patterns(&self, patterns: &[(String, String)]) {
        let Some(prefetch) = &self.prefetch else {
            return;
        };
        // A hint observes nothing for the analysis snapshot (W6R): the
        // expansion's own lookups are recorded where it makes them.
        let targets = crate::observed_fs::discard(|| {
            let _guard = crate::repository_demand::no_demand();
            let mut targets = Vec::new();
            for (repository, pattern) in patterns {
                if pattern.starts_with('-') {
                    break;
                }
                let all = match pattern.rsplit_once(':') {
                    Some((base, "all")) => {
                        if base == "..." || base.ends_with("/...") {
                            continue;
                        }
                        true
                    }
                    Some((_, "*" | "all-targets")) => break,
                    _ => false,
                };
                if let Ok(label) = self.repositories.parse(pattern, repository, "") {
                    let name = (!all).then(|| label.name.to_string());
                    targets.push((label.package_id(), name));
                }
            }
            targets
        });
        prefetch.submit_targets(targets, 0, false);
    }

    /// TargetPatternUtil.expandTargetPatterns for registered toolchains
    /// (above) or execution platforms (RegisteredExecutionPlatformsFunction.HAS_PLATFORM_INFO,
    /// :66-68: wildcards keep the rules PlatformLookupUtil.hasPlatformInfo
    /// accepts, :160-173 — `platform`, and the alias-like rules that do not
    /// resolve toolchains; explicit labels are kept whatever they are).
    fn expand_registration_patterns(
        &mut self,
        patterns: &[(String, String)],
        kind: Registration,
    ) -> Result<Vec<Label>, ResolutionError> {
        let _shared = incremental::SharedScope::enter("expand_registration_patterns");
        expand_registration_patterns_in(&mut EngineLoader(self), patterns, kind)
    }

    /// The modules' execution platform registrations (patterns with the
    /// repository each is parsed in), computed once per build: the other
    /// modules' need the module graph, resolved when `resolve` (a rule that
    /// resolves toolchains) or already resolved
    /// (crate::repository::RepositorySet::execution_platform_registrations);
    /// an incomplete list is not kept.
    fn module_execution_platforms(
        &mut self,
        resolve: bool,
    ) -> Result<Vec<(String, String)>, String> {
        let _shared = incremental::SharedScope::enter("module_execution_platforms");
        if let Some(found) = &self.module_execution_platforms {
            return found.clone();
        }
        let flatten = |registrations: Vec<(String, Vec<String>)>| -> Vec<(String, String)> {
            registrations
                .into_iter()
                .flat_map(|(repository, patterns)| {
                    patterns
                        .into_iter()
                        .map(move |pattern| (repository.clone(), pattern))
                })
                .collect()
        };
        match self.repositories.execution_platform_registrations(resolve) {
            Ok((registrations, complete)) => {
                let found = flatten(registrations);
                if complete {
                    self.module_execution_platforms = Some(Ok(found.clone()));
                }
                Ok(found)
            }
            Err(error) => {
                self.module_execution_platforms = Some(Err(error.clone()));
                Err(error)
            }
        }
    }

    /// The dependency edges of a configured rule: its attribute edges and,
    /// for a Starlark test rule in the built-in profile (where
    /// `@bazel_tools` and the default `test` exec group exist, D3 of
    /// docs/TEST_FLAGS.md), the implicit test-runner attributes
    /// (TEST_RUNNER_ATTRIBUTES), so they are analyzed and their packages'
    /// repositories reach the target's repository mapping manifest
    /// (RuleContext.getTransitivePackagesForRunfileRepoMappingManifest; N23g).
    fn rule_edges(&self, rule: &Rule, config: ConfigId) -> Vec<Edge> {
        let mut edges = dependency_edges(rule);
        // JavaPluginsFlagAliasRule's late-bound :java_plugins: only the
        // selected configuration's plugins, never the universe of flag values.
        // Keeping these in the ordinary edge path also records their packages,
        // source/bzl inputs and configured cquery/snapshot dependencies.
        if matches!(rule.kind, RuleKind::Native("java_plugins_flag_alias")) {
            let mut seen = BTreeSet::new();
            edges.extend(
                self.configurations
                    .get(config)
                    .native
                    .plugins
                    .iter()
                    .filter(|label| seen.insert(*label))
                    .map(|label| Edge {
                        label: label.to_string(),
                        attribute: ":java_plugins".to_owned(),
                        cfg: EdgeCfg::Exec(None),
                    }),
            );
        }
        // FilegroupRule (rules/filegroup/FilegroupRule.java:36-80): `data`
        // (after `srcs`), target-configuration prerequisites that only
        // contribute runfiles (Filegroup.java:80-104).
        if let (RuleKind::Filegroup, Some(native)) = (&rule.kind, &rule.native) {
            edges.extend(native.labels("data").into_iter().map(|label| Edge {
                label,
                attribute: "data".to_owned(),
                cfg: EdgeCfg::Target,
            }));
        }
        // StarlarkDocExtractRule (rules/starlarkdocextract/
        // StarlarkDocExtractRule.java:33-139): `src` and `deps` are
        // target-configuration prerequisites (their files are read).
        if let (RuleKind::Native("starlark_doc_extract"), Some(native)) = (&rule.kind, &rule.native)
        {
            if let Some(crate::custom_rule::AttrValue::Label(Some(src))) = native.attrs.get("src") {
                edges.push(Edge {
                    label: src.clone(),
                    attribute: "src".to_owned(),
                    cfg: EdgeCfg::Target,
                });
            }
            edges.extend(native.labels("deps").into_iter().map(|label| Edge {
                label,
                attribute: "deps".to_owned(),
                cfg: EdgeCfg::Target,
            }));
        }
        // TestSuiteRule (rules/test/TestSuiteRule.java:96-110): `tests`,
        // then `$implicit_tests`, both in the target configuration.
        if let (RuleKind::Native("test_suite"), Some(native)) = (&rule.kind, &rule.native) {
            let edge = |label: String, attribute: &str| Edge {
                label,
                attribute: attribute.to_owned(),
                cfg: EdgeCfg::Target,
            };
            edges.extend(
                native
                    .labels("tests")
                    .into_iter()
                    .map(|label| edge(label, "tests")),
            );
            edges.extend(
                self.implicit_tests(rule)
                    .iter()
                    .map(|label| edge(label.to_string(), "$implicit_tests")),
            );
        }
        let test = rule
            .custom
            .as_ref()
            .is_some_and(|custom| custom.declaration.builtin.kind.test);
        if test && self.repositories.root("bazel_tools").is_ok() {
            edges.extend(
                TEST_RUNNER_ATTRIBUTES
                    .iter()
                    .map(|(attribute, label)| Edge {
                        label: (*label).to_owned(),
                        attribute: (*attribute).to_owned(),
                        cfg: EdgeCfg::Exec(Some(
                            crate::exec_groups::TEST_EXEC_GROUP_NAME.to_owned(),
                        )),
                    }),
            );
            if let Some(edge) = coverage_report_generator_edge(
                self.configurations.get(config).native.collect_code_coverage,
            ) {
                edges.push(edge);
            }
        }
        // The late-bound run_under attribute (after `:coverage_support`,
        // getTestBaseRule order), null in an exec configuration.
        if test
            && let Some(run_under) = &self.run_under
            && !self.configurations.get(config).native.is_exec
        {
            let label = &run_under.label;
            let exec = self.run_under_exec_edge(run_under);
            edges.push(Edge {
                label: format!("@@{}//{}:{}", label.repository, label.package, label.name),
                attribute: RUN_UNDER_ATTRIBUTES[usize::from(!run_under.exec)].to_owned(),
                cfg: if exec {
                    EdgeCfg::Exec(Some(crate::exec_groups::TEST_EXEC_GROUP_NAME.to_owned()))
                } else {
                    EdgeCfg::Target
                },
            });
        }
        edges
    }

    /// The label attribute edges of a native rule that only an aspect
    /// application on it resolves, beyond [`Self::rule_edges`] (which its
    /// own analysis needs): every other dependency label attribute of the
    /// rule class (`toolchain_type`, `target_settings`, `parents`,
    /// `required_settings`, `constraint_values`, `flag_values`, the common
    /// `aspect_hints`/`compatible_with`/`restricted_to`/
    /// `*_compatible_with`) in the target configuration, and the private
    /// prerequisites with a fixed default (`$genrule_setup`, the
    /// config_feature_flag allowlist; exec-configured). They are
    /// `ctx.rule.attr` Targets and edges aspects propagate along
    /// (StarlarkRuleContext.java:300-303; AspectResolutionHelpers over the
    /// rule's attributes). Empty for Starlark rules.
    fn native_aspect_edges(&self, rule: &Rule) -> Vec<Edge> {
        use crate::native_rules::{NativeType, PrivateAttrKind};
        let (None, Some(native)) = (&rule.custom, &rule.native) else {
            return Vec::new();
        };
        let Some(class) = crate::native_rules::rule_class(&native.rule_class) else {
            return Vec::new();
        };
        let covered: BTreeSet<String> = dependency_edges(rule)
            .into_iter()
            .map(|edge| edge.attribute)
            .chain(["srcs", "tools", "toolchains", "data", "tests"].map(str::to_owned))
            .collect();
        let mut edges = Vec::new();
        let target = |label: String, attribute: &str| Edge {
            label,
            attribute: attribute.to_owned(),
            cfg: EdgeCfg::Target,
        };
        for attribute in &class.attrs {
            let name = attribute.name;
            if covered.contains(name) || name == "exec_group_compatible_with" {
                continue;
            }
            match (attribute.ty, native.attrs.get(name)) {
                (NativeType::Label, Some(crate::custom_rule::AttrValue::Label(Some(label)))) => {
                    edges.push(target(label.clone(), name));
                }
                (NativeType::LabelList, _) => {
                    edges.extend(native.labels(name).into_iter().map(|l| target(l, name)));
                }
                (
                    NativeType::LabelKeyedStringDict,
                    Some(crate::custom_rule::AttrValue::LabelKeyedStringDict(entries)),
                ) => {
                    edges.extend(entries.iter().map(|(l, _)| target(l.clone(), name)));
                }
                _ => {}
            }
        }
        for private in crate::native_rules::aspect_private_attributes(&native.rule_class) {
            if let PrivateAttrKind::Label { label, exec } = private.kind
                && self.repositories.root("bazel_tools").is_ok()
            {
                edges.push(Edge {
                    label: label.to_owned(),
                    attribute: private.native.to_owned(),
                    cfg: if exec {
                        EdgeCfg::Exec(None)
                    } else {
                        EdgeCfg::Target
                    },
                });
            }
        }
        edges
    }

    /// The test properties of a test rule target (TestTargetProperties;
    /// RuleConfiguredTargetBuilder.initializeTestProvider's shard_count
    /// checks, analysis/RuleConfiguredTargetBuilder.java:470-484) and its
    /// location; `None` for any other target.
    pub fn test_rule_info(
        &mut self,
        label: &Label,
    ) -> Result<Option<(crate::test_command::TestRuleInfo, Option<String>)>, String> {
        // A requested label's own lookup (incremental analysis: not a
        // global package; a changed package's labels are looked up again).
        let _pattern = incremental::PatternScope::enter();
        let Target::Rule(rule) = self.target(label)? else {
            return Ok(None);
        };
        test_rule_info_of(label, &rule, ShardSelect::Reject)
    }

    /// Loading/filter metadata only. TestProvider validation belongs after the
    /// configured result has passed compatibility checking.
    pub fn test_selection_info(
        &mut self,
        label: &Label,
    ) -> Result<Option<(crate::test_command::TestRuleInfo, Option<String>)>, String> {
        // A requested label's own lookup (incremental analysis: not a
        // global package; a changed package's labels are looked up again).
        let _pattern = incremental::PatternScope::enter();
        let Target::Rule(rule) = self.target(label)? else {
            return Ok(None);
        };
        test_rule_info_of(label, &rule, ShardSelect::Ignore)
    }

    /// [`Self::test_rule_info`] for the target pattern phase's filters
    /// (FilteringPolicies.FILTER_TESTS, TestFilter): a select() in
    /// `shard_count` is no error there; a `build` never runs the test.
    fn test_filter_info(
        &mut self,
        label: &Label,
    ) -> Result<Option<crate::test_command::TestRuleInfo>, String> {
        let Target::Rule(rule) = self.target(label)? else {
            return Ok(None);
        };
        Ok(test_rule_info_of(label, &rule, ShardSelect::Ignore)?.map(|(info, _)| info))
    }

    /// TargetPatternPhaseFunction (skyframe/TargetPatternPhaseFunction.java
    /// :75-250) for `build` and `test`: the targets of every pattern
    /// (FILTER_MANUAL, negative patterns subtracted, `select_filtered`);
    /// with `determine_tests` (`test`) or `--build_tests_only` the tests
    /// (determineTests, :408-500: each positive pattern's tests and test
    /// suites, FilteringPolicies.FILTER_TESTS, a negative pattern's targets
    /// unfiltered, each expanded by TestsForTargetPatternFunction, then the
    /// command-line TestFilter `accepts`); `--build_tests_only` builds just
    /// those, `test` adds them to the targets; with `--expand_test_suites`
    /// (default) every test_suite among the targets is replaced by its
    /// tests. Test suites expand strictly (TestExpansionValue.key(target,
    /// true), TestsForTargetPatternFunction.java:52), once per suite (the
    /// Skyframe value): a member that is neither a test nor a test suite is
    /// an error event, and the expansion still yields the suite's tests.
    pub fn target_pattern_phase(
        &mut self,
        patterns: &[String],
        relative_directory: &str,
        options: &TargetPatternPhaseOptions<'_>,
    ) -> Result<TargetPatternPhase, String> {
        // Parallel fetching (crate::repository_speculation) while the
        // patterns load: the direct and extension-generated repositories
        // a file the loader enters loads from execute ahead of their
        // sequential demand (`RepositorySet::warm_loads`), as Bazel fetches
        // a file's loads as one batch. Phase 1 starts its own pool.
        let speculating = self.start_pattern_speculation();
        let pattern = incremental::PatternScope::enter();
        let result = self.target_pattern_phase_loaded(patterns, relative_directory, options);
        drop(pattern);
        if speculating {
            self.repositories.stop_speculation();
        }
        // `bazel-rs affected`'s analysis scope (crate::affected::SCOPE_VAR).
        result.and_then(|phase| self.apply_affected_scope(phase))
    }

    /// The speculation pool of the target pattern phase
    /// ([`Self::target_pattern_phase`]), on the conditions of phase 1's
    /// (`start_prefetch`). Whether it started.
    pub(super) fn start_pattern_speculation(&mut self) -> bool {
        if self.loading_phase_threads <= 1
            || !self.repositories.prefetch_allowed()
            || std::env::var_os("BAZEL_RS_LOADING_NO_DEMAND").is_some()
            || std::env::var_os("BAZEL_RS_DEBUG_NO_PREFETCH").is_some()
            || (crate::observed_fs::recording()
                && std::env::var_os("BAZEL_RS_SNAPSHOT_PREFETCH").is_some_and(|value| value == "0"))
        {
            return false;
        }
        // Computed on the coordinator first (recorded, W6R), as phase 1's.
        let _ = self.repositories.source_cache_path();
        self.repositories.start_speculation(
            self.loading_phase_threads,
            Arc::new(|| {}),
            loading_jitter_millis(),
        );
        true
    }

    fn target_pattern_phase_loaded(
        &mut self,
        patterns: &[String],
        relative_directory: &str,
        options: &TargetPatternPhaseOptions<'_>,
    ) -> Result<TargetPatternPhase, String> {
        let mut failures = PatternFailures::default();
        // `bazel-rs affected --include_manual`: wildcards keep `manual`
        // rules (crate::affected::INCLUDE_MANUAL_VAR, query's semantics).
        let filter_manual = !crate::affected::include_manual();
        let selected = if self.keep_going {
            self.select_keep_going(patterns, relative_directory, filter_manual, &mut failures)
        } else {
            self.select_filtered_as(patterns, relative_directory, filter_manual, true)?
        };
        // mergeAll's TargetUtils.tagFilter(--build_tag_filters)
        // (TargetPatternPhaseFunction.java:372-373, TargetUtils.java:366-386):
        // a rule passes on its rule tags, any other target only without
        // required tags. Tests determined below are not filtered.
        let selected = if options.build_tag_filters.is_empty() {
            selected
        } else {
            let (required, excluded) =
                crate::test_command::sort_tags_by_sense(options.build_tag_filters);
            let mut kept = Vec::new();
            for label in selected {
                if required.is_empty() && excluded.is_empty() {
                    kept.push(label);
                    continue;
                }
                let tags = match self.target(&label)? {
                    Target::Rule(rule) => match self.test_filter_info(&label)? {
                        Some(info) => info.rule_tags(),
                        None => rule.tags().iter().cloned().collect(),
                    },
                    _ => {
                        if required.is_empty() {
                            kept.push(label);
                        }
                        continue;
                    }
                };
                if crate::test_command::matches_filters(&tags, &required, &excluded, false) {
                    kept.push(label);
                }
            }
            kept
        };
        let mut expansions = TestExpansions::default();
        let mut tests = None;
        let mut all_excluded = false;
        let mut pattern_error = false;
        if options.determine_tests || options.build_tests_only {
            let (found, filtered, error) =
                self.determine_tests(patterns, relative_directory, options, &mut expansions)?;
            all_excluded = found.is_empty() && !filtered.is_empty();
            pattern_error = error;
            tests = Some(found);
        }
        let mut targets: BTreeSet<Label> = selected.into_iter().collect();
        let mut tests_to_run = None;
        if let Some(found) = tests {
            if options.build_tests_only {
                targets = found.iter().cloned().collect();
            } else {
                targets.extend(found.iter().cloned());
            }
            if options.determine_tests {
                tests_to_run = Some(found);
            }
        }
        let mut build = BTreeSet::new();
        let mut post_expansion_error = false;
        // Incremental analysis may change the requested labels of a plain
        // `build` pattern phase only (crate::snapshot::incremental).
        let simple = !self.keep_going
            && options.build_tag_filters.is_empty()
            && !options.determine_tests
            && !options.build_tests_only;
        for label in targets {
            // Every selected label's package is loaded: a lookup, no
            // filesystem facts of source-file targets.
            if options.expand_test_suites && self.loaded_test_suite(&label) {
                // What the expansion reads (crate::snapshot::incremental:
                // the labels of those packages never change incrementally).
                let suite = incremental::SuiteScope::enter();
                self.track_suite_package(&label);
                let expanded = self.tests_in_suite(&label, &mut expansions, &mut Vec::new());
                drop(suite);
                let (expanded, error) = expanded?;
                for test in &expanded {
                    self.track_suite_package(test);
                }
                post_expansion_error |= error;
                build.extend(expanded);
            } else {
                build.insert(label);
            }
        }
        self.track_patterns_simple(simple);
        let PatternFailures { loading, skipped } = failures;
        self.record_explicit_targets(patterns, relative_directory);
        Ok(TargetPatternPhase {
            build: build.into_iter().collect(),
            tests: tests_to_run.map(|tests| tests.into_iter().collect()),
            all_excluded,
            errors: expansions.events,
            pattern_error: pattern_error || !loading.is_empty() || !skipped.is_empty(),
            post_expansion_error,
            loading_errors: loading,
            skipped,
        })
    }

    /// [`Self::select_filtered`] of a keep-going build (FILTER_MANUAL;
    /// getTargetsToBuild and mergeAll, TargetPatternPhaseFunction.java
    /// :280-370 under --keep_going): a pattern that does not parse, or whose
    /// evaluation fails, is skipped (`Skipping 'PATTERN': MESSAGE`; the
    /// parse failures first, as Bazel parses every pattern before it
    /// evaluates any); a wildcard keeps the packages that load and skips
    /// the others, their errors recorded in loading order (natively a
    /// package with errors contributes no targets, docs/KEEP_GOING.md).
    fn select_keep_going(
        &mut self,
        patterns: &[String],
        relative_directory: &str,
        filter_manual: bool,
        failures: &mut PatternFailures,
    ) -> Vec<Label> {
        let mut parsed = Vec::new();
        for pattern in patterns {
            match crate::target_pattern::parse(pattern, relative_directory) {
                Ok(pattern) => parsed.push(pattern),
                Err(message) => failures
                    .skipped
                    .push(format!("Skipping '{pattern}': {message}")),
            }
        }
        let mut selected = BTreeSet::new();
        for pattern in &parsed {
            let filter = filter_manual && !pattern.negative;
            self.pattern_load_errors = Some(Vec::new());
            let expanded = self.expand_pattern(pattern, filter, true);
            for error in self.pattern_load_errors.take().unwrap_or_default() {
                if !failures.loading.contains(&error) {
                    failures.loading.push(error);
                }
            }
            match expanded {
                Ok(targets) if pattern.negative => {
                    selected.retain(|label| !targets.contains(label));
                }
                Ok(targets) => selected.extend(targets),
                Err(error) => {
                    let message = error.into_message();
                    // A package's targets whose BUILD file does not compile
                    // (B110): a package with errors and no targets, its
                    // report an error, the pattern no failure (genuine
                    // tests/fixtures/syntax_errors `build_b_missing_comma_all_kg`).
                    if matches!(
                        pattern.kind,
                        crate::target_pattern::Kind::TargetsInPackage { .. }
                    ) && let Some(report) = crate::bazel_syntax::build_report(&message, |_| true)
                    {
                        for event in crate::failure_console::events(&message) {
                            let event = crate::failure_console::printed(event).to_owned();
                            if !failures.loading.contains(&event) {
                                failures.loading.push(event);
                            }
                        }
                        failures.loading.push(format!(
                            "package contains errors: {}: {}",
                            report.package, report.first_message
                        ));
                        continue;
                    }
                    // A package's events first (as loading errors, before
                    // the warning), the pattern's own message skipped (B107).
                    let message = package_error_message(pattern, message);
                    let events = crate::failure_console::events(&message);
                    let (last, earlier) = events.split_last().expect("an error has an event");
                    for event in earlier {
                        let event = crate::failure_console::printed(event).to_owned();
                        if !failures.loading.contains(&event) {
                            failures.loading.push(event);
                        }
                    }
                    failures.skipped.push(format!(
                        "Skipping '{}': {}",
                        pattern.original,
                        crate::failure_console::printed(last)
                    ));
                }
            }
        }
        selected.into_iter().collect()
    }

    /// TargetPatternPhaseFunction.determineTests (:408-500): the tests of
    /// the patterns in order (a positive pattern adds the expansion of its
    /// FILTER_TESTS targets, a negative one removes the expansion of its
    /// unfiltered targets), then the TestFilter; the tests and the
    /// ResolvedTargets' filtered set (non-empty: "All specified test
    /// targets were excluded by filters") and whether an expansion failed.
    fn determine_tests(
        &mut self,
        patterns: &[String],
        relative_directory: &str,
        options: &TargetPatternPhaseOptions<'_>,
        expansions: &mut TestExpansions,
    ) -> Result<(BTreeSet<Label>, BTreeSet<Label>, bool), String> {
        // Under --keep_going the patterns and packages the targets to build
        // skipped (and reported) are skipped here too.
        let parsed = patterns
            .iter()
            .map(|pattern| crate::target_pattern::parse(pattern, relative_directory))
            .filter(|parsed| !(self.keep_going && parsed.is_err()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut tests = BTreeSet::new();
        let mut filtered = BTreeSet::new();
        let mut has_error = false;
        for pattern in &parsed {
            if self.keep_going {
                self.pattern_load_errors = Some(Vec::new());
            }
            // FILTER_TESTS skips `manual` tests (FilteringPolicies.java
            // :81-87) unless `affected --include_manual` asks for them.
            let expanded = self.expand_pattern(
                pattern,
                !pattern.negative && !crate::affected::include_manual(),
                true,
            );
            if self.keep_going {
                has_error |= self
                    .pattern_load_errors
                    .take()
                    .is_some_and(|errors| !errors.is_empty());
                if expanded.is_err() {
                    has_error = true;
                    continue;
                }
            }
            let mut targets = expanded.map_err(PatternError::into_message)?;
            if !pattern.negative {
                // FilterTests (pkgcache/FilteringPolicies.java:81-87).
                let mut kept = BTreeSet::new();
                for label in targets {
                    if self.test_filter_info(&label)?.is_some() || self.is_test_suite(&label)? {
                        kept.insert(label);
                    }
                }
                targets = kept;
            }
            // TestsForTargetPatternFunction.compute (:42-68).
            let mut expanded = BTreeSet::new();
            for label in targets {
                if self.is_test_suite(&label)? {
                    let (labels, error) =
                        self.tests_in_suite(&label, expansions, &mut Vec::new())?;
                    has_error |= error;
                    expanded.extend(labels);
                } else {
                    expanded.insert(label);
                }
            }
            if pattern.negative {
                for label in expanded {
                    if tests.remove(&label) {
                        filtered.insert(label);
                    }
                }
            } else {
                for label in expanded {
                    filtered.remove(&label);
                    tests.insert(label);
                }
            }
        }
        // testTargetsBuilder.filter(testFilter) (:497): TestFilter.apply
        // (pkgcache/TestFilter.java:128-170) over the test rules.
        let mut kept = BTreeSet::new();
        for label in tests {
            match self.test_filter_info(&label)? {
                Some(info) if !(options.test_filter)(&info) => {
                    filtered.insert(label);
                }
                _ => {
                    kept.insert(label);
                }
            }
        }
        Ok((kept, filtered, has_error))
    }

    fn is_test_suite(&mut self, label: &Label) -> Result<bool, String> {
        Ok(matches!(
            self.target(label)?,
            Target::Rule(rule) if matches!(rule.kind, RuleKind::Native("test_suite"))
        ))
    }

    /// Whether `label` is a test_suite rule of its loaded package.
    fn loaded_test_suite(&self, label: &Label) -> bool {
        self.packages
            .get(&label.package_id())
            .and_then(|package| package.get(label))
            .is_some_and(|rule| matches!(rule.kind, RuleKind::Native("test_suite")))
    }

    /// TestExpansionFunction.computeExpandedTests with `strict`
    /// (skyframe/TestExpansionFunction.java:58-136, TestsForTargetPattern's
    /// key): the test rules of `tests` (a member that is neither a test nor
    /// a test suite is the error event `in test_suite rule 'L': expecting a
    /// test or a test_suite rule but 'M' is not one.` at the suite), the
    /// test rules of `$implicit_tests` (the package's non-manual tests
    /// matching the suite's tags when `tests` is empty,
    /// TestSuiteImplicitTestsAccumulator), filtered by the suite's tags
    /// (TestTargetUtils.filterTests: `tags` plus `size`), plus the
    /// expansion of every test_suite in `tests` (not filtered again). One
    /// value per suite and build (`expansions`), so an event is reported
    /// once; the flag is the value's ResolvedTargets.hasError.
    fn tests_in_suite(
        &mut self,
        suite: &Label,
        expansions: &mut TestExpansions,
        active: &mut Vec<Label>,
    ) -> Result<(BTreeSet<Label>, bool), String> {
        use crate::test_command::{matches_filters, sort_tags_by_sense};
        if let Some(value) = expansions.values.get(suite) {
            return Ok(value.clone());
        }
        if active.contains(suite) {
            return Err(format!("cycle in test_suite expansion at {suite}"));
        }
        let Target::Rule(rule) = self.target(suite)? else {
            return Ok((BTreeSet::new(), false));
        };
        let native = rule.native.clone().unwrap_or_default();
        let mut has_error = false;
        // The tests with their filter tags, then the nested suites.
        let mut result = Vec::new();
        let mut suites = Vec::new();
        for text in native.labels("tests") {
            let label = self.resolve_rule_src(&rule, &text)?;
            match self.target(&label)? {
                Target::Rule(member) if test_suite_filter_tags(&member).is_some() => {
                    result.push((label, test_suite_filter_tags(&member)));
                }
                Target::Rule(member) if matches!(member.kind, RuleKind::Native("test_suite")) => {
                    suites.push(label);
                }
                _ => {
                    expansions.events.push(located(
                        rule.location.as_deref(),
                        format!(
                            "in test_suite rule '{suite}': expecting a test or a test_suite rule but '{label}' is not one."
                        ),
                    ));
                    has_error = true;
                }
            }
        }
        for label in self.implicit_tests(&rule) {
            if let Target::Rule(member) = self.target(&label)? {
                result.push((label, test_suite_filter_tags(&member)));
            }
        }
        let (required, excluded) = sort_tags_by_sense(&native.tags);
        let mut kept = BTreeSet::new();
        for (label, tags) in result {
            if let Some(tags) = tags
                && matches_filters(&tags, &required, &excluded, true)
            {
                kept.insert(label);
            }
        }
        active.push(suite.clone());
        for nested in suites {
            let (expanded, error) = self.tests_in_suite(&nested, expansions, active)?;
            has_error |= error;
            kept.extend(expanded);
        }
        active.pop();
        expansions
            .values
            .insert(suite.clone(), (kept.clone(), has_error));
        Ok((kept, has_error))
    }

    /// A test_suite's `$implicit_tests` (AttributeProvider.java:386-401 with
    /// TestSuiteImplicitTestsAccumulator, packages/
    /// TestSuiteImplicitTestsAccumulator.java:66-95): when `tests` is empty,
    /// the test rules of its (loaded) package without the `manual` tag whose
    /// `tags` and `size` match the suite's tags, sorted; otherwise none.
    fn implicit_tests(&self, suite: &Rule) -> Vec<Label> {
        implicit_tests_in(
            self.packages
                .get(&suite.label.package_id())
                .map(|package| &**package),
            suite,
        )
    }

    /// RunCommand.isExecutable of `label` (Runnable).
    pub fn runnable(&mut self, label: &Label) -> Result<Runnable, String> {
        // A requested label's own lookup (incremental analysis: not a
        // global package; a changed package's labels are looked up again).
        let _pattern = incremental::PatternScope::enter();
        Ok(match self.target(label)? {
            Target::Source(_) | Target::Output(..) => Runnable::Yes,
            Target::Rule(rule) if forwards(&rule) => Runnable::Yes,
            Target::Rule(rule) => match &rule.custom {
                Some(custom) if custom.declaration.builtin.kind.test => Runnable::Test,
                Some(custom) if custom.declaration.builtin.kind.executable => Runnable::Yes,
                // Rule.isExecutable: the nonconfigurable `executable`
                // attribute (packages/Rule.java:856-864).
                None if genrule_is_executable(&rule) => Runnable::Yes,
                _ => Runnable::No,
            },
        })
    }

    /// Phase 2 of one planned target (in plan order): runs Starlark
    /// implementations and plans actions (ActionPlanning).
    //
    /// The dependency view of one edge (N58: shared with aspect
    /// applications): the resolved target's artifacts, providers (with the
    /// framework OutputGroupInfo), runfiles and the one shared `Target`
    /// value (N55) — everything a consumer's `ctx.attr` entry holds
    /// (DependencyResolver + ConfiguredTargetAndData).
    ///
    /// Memoized per edge key, the requested label in the edge's
    /// configuration (W1a, PLAN-L1 §2.1): the first edge builds the view
    /// (Self::dependency_view) after the dependency committed, when its
    /// every input is final; later edges share it. Errors are never
    /// memoized. `BAZEL_RS_VERIFY_VIEWS=1` rebuilds the view on every
    /// later edge and panics when the memoized one went stale.
    #[allow(clippy::too_many_arguments)]
    fn plan_dependency_view(
        &mut self,
        configured: &mut ConfiguredNodes,
        dry: &mut DryMap,
        custom_providers: &mut KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>,
        provider_keys: &mut KeyMap<Vec<String>>,
        runfiles_info: &mut KeyMap<Arc<crate::runfiles::TargetRunfiles>>,
        artifact_index: &mut ArtifactIndex,
        declared: &mut Declared,
        native_output_groups: &mut BTreeMap<
            ConfiguredTargetKey,
            starlark::values::OwnedFrozenValue,
        >,
        validation: &mut BTreeMap<ConfiguredTargetKey, crate::starlark_types::Depset>,
        target_identities: &mut TargetIdentities,
        views: &mut DependencyViews,
        label: &Label,
        edge_config: ConfigId,
    ) -> Result<DependencyTarget, String> {
        let key = ConfiguredTargetKey::new(label.clone(), edge_config);
        if let Some(frozen) = self.frozen_walk.clone() {
            // S3: the walk's memos are shared with the workers' prepares.
            return self.frozen_dependency_view(
                &frozen,
                configured,
                dry,
                custom_providers,
                provider_keys,
                runfiles_info,
                artifact_index,
                declared,
                native_output_groups,
                validation,
                target_identities,
                label,
                edge_config,
            );
        }
        if let Some(view) = views.get(&key).cloned() {
            // W0-A view counters: the W1a memo answered, nothing was built.
            crate::plan_timings::note_dependency_view(&(label, edge_config), false);
            if verify_views() {
                let rebuilt = self.dependency_view(
                    configured,
                    dry,
                    custom_providers,
                    provider_keys,
                    runfiles_info,
                    artifact_index,
                    declared,
                    native_output_groups,
                    validation,
                    target_identities,
                    label,
                    edge_config,
                );
                verify_view(&key, &view, rebuilt);
            }
            // What the miss path registered is visible from this turn on,
            // as if this view had registered it (P3: it may have been
            // registered by a target prepared ahead of its turn).
            let ahead_built = if !artifact_index.walking() {
                None
            } else if self.ahead {
                self.view_artifacts.get(&key).cloned()
            } else {
                // Visible from this turn on: once is enough.
                self.view_artifacts.remove(&key)
            };
            if let Some(artifacts) = ahead_built {
                for artifact in artifacts.iter() {
                    register_artifact(artifact_index, &artifact.file, artifact);
                }
            }
            // The lookups the miss path made count for this frame too.
            if self.tracking()
                && let Some(accessed) = self.view_accesses.get(&key).cloned()
            {
                for label in accessed.iter() {
                    self.track_access(label);
                }
            }
            return Ok(view);
        }
        crate::plan_timings::note_dependency_view(&(label, edge_config), true);
        let tracking = self.tracking();
        if tracking {
            self.access_capture.push(Vec::new());
        }
        let view = self.dependency_view(
            configured,
            dry,
            custom_providers,
            provider_keys,
            runfiles_info,
            artifact_index,
            declared,
            native_output_groups,
            validation,
            target_identities,
            label,
            edge_config,
        );
        if tracking {
            let mut accessed = self.access_capture.pop().unwrap_or_default();
            if let Some(outer) = self.access_capture.last_mut() {
                outer.extend(accessed.iter().cloned());
            }
            if view.is_ok() {
                let mut seen = HashSet::new();
                accessed.retain(|label| seen.insert(label.clone()));
                self.view_accesses.insert(key.clone(), accessed.into());
            }
        }
        let view = view?;
        views.insert(key, view.clone());
        Ok(view)
    }

    /// Build the dependency view of one edge key (the miss path of
    /// Self::plan_dependency_view, the per-edge code before W1a). The
    /// dependency's artifacts are registered in `artifact_index` (a source
    /// file's on its first view, W1b registration invariant); everything
    /// else a consumer reaches through the view — provider payloads,
    /// runfiles — was registered by its producer.
    #[allow(clippy::too_many_arguments)]
    fn dependency_view(
        &mut self,
        configured: &mut ConfiguredNodes,
        dry: &mut DryMap,
        custom_providers: &mut KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>,
        provider_keys: &mut KeyMap<Vec<String>>,
        runfiles_info: &mut KeyMap<Arc<crate::runfiles::TargetRunfiles>>,
        artifact_index: &mut ArtifactIndex,
        declared: &mut Declared,
        native_output_groups: &mut BTreeMap<
            ConfiguredTargetKey,
            starlark::values::OwnedFrozenValue,
        >,
        validation: &mut BTreeMap<ConfiguredTargetKey, crate::starlark_types::Depset>,
        target_identities: &mut TargetIdentities,
        label: &Label,
        edge_config: ConfigId,
    ) -> Result<DependencyTarget, String> {
        let maps = MapReads {
            dry: Some(dry),
            custom_providers: Some(custom_providers),
            provider_keys: Some(provider_keys),
            runfiles_info: Some(runfiles_info),
            declared: Some(declared),
            validation: Some(validation),
            repositories: None,
        };
        let reads = ViewReads {
            configured,
            reads: &maps,
        };
        Self::dependency_view_in(
            &mut prepare::CoordViews {
                engine: self,
                artifact_index,
                native_output_groups,
                target_identities,
            },
            &reads,
            label,
            edge_config,
        )
    }

    /// [`Self::dependency_view`] over a context: the coordinator's
    /// ([`prepare::CoordViews`]) or a prepare off the coordinator
    /// ([`prepare::SharedPrepare`], S2).
    fn dependency_view_in<C: prepare::ViewCx>(
        cx: &mut C,
        reads: &ViewReads<'_>,
        label: &Label,
        edge_config: ConfigId,
    ) -> Result<DependencyTarget, String> {
        let ViewReads { configured, reads } = *reads;
        if Self::target_incompatibility_in(cx, configured, label, edge_config)?.is_some() {
            return Self::incompatible_dependency_view_in(cx, configured, label, edge_config);
        }
        let mut artifacts = Self::shared_artifacts_in(cx, label, edge_config, reads)?;
        // A list made for this view (a source or output file's, not a
        // planned target's files to build): its source artifacts are the
        // index's equal ones where registered.
        if let Some(list) = Arc::get_mut(&mut artifacts) {
            for artifact in list.iter_mut() {
                if artifact.producer.is_none()
                    && let Some(known) = cx.known_source(artifact)
                {
                    *artifact = known;
                }
            }
        }
        if order_audit::enabled() {
            order_audit::note_view_artifacts(&artifacts);
        }
        let files = artifacts.iter().map(Artifact::file).collect::<Vec<_>>();
        for artifact in artifacts.iter() {
            cx.register(&artifact.file, artifact);
        }
        if cx.ahead() {
            // Stamped with the turn of the target prepared ahead: a memo
            // hit at an earlier turn registers them again (Self::plan_dependency_view).
            cx.note_view_artifacts(
                ConfiguredTargetKey::new(label.clone(), edge_config),
                artifacts,
            );
        }
        let dependency = ConfiguredTargetKey::new(label.clone(), edge_config);
        let forwarded = cx.engine().forwarded_actual(configured, &dependency);
        let actual = forwarded.clone().unwrap_or_else(|| label.clone());
        let target = cx.target(&actual)?;
        // The alias chain's end, in the same configuration
        // (Self::alias_chain), under the configuration a rule
        // transition analyzed it in when it delegated
        // (Self::delegated_config): two edges whose pre-transition
        // configurations converge see the actual's one analysis.
        let actual_key = ConfiguredTargetKey::new(
            actual.clone(),
            cx.engine().delegated_config(
                &ConfiguredTargetKey::new(actual.clone(), edge_config),
                edge_config,
            ),
        );
        let is_rule = matches!(&target, Target::Rule(rule) if !matches!(rule.kind, RuleKind::PackageGroup(_)));
        let runfiles =
            dependency_runfiles(&target, &files, reads.runfiles_info(&actual_key).as_ref());
        let mut providers = reads.providers(&dependency).unwrap_or_default();
        // Every rule target has an OutputGroupInfo
        // (RuleConfiguredTargetBuilder.java:155-173): a native rule's
        // is the HIDDEN_TOP_LEVEL group of its default runfiles plus
        // the `_validation` group propagated from its prerequisites
        // (Self::planned_validation; a Starlark rule carries its group in
        // its providers already), built once per configured target, both
        // composed of the existing sets (W1c).
        if is_rule && !providers.contains_key(crate::output_group_info::PROVIDER_ID) {
            let value = cx.native_output_group(&actual_key, &mut |engine: &Engine| {
                crate::output_group_info::freeze(
                    runfiles.hidden_top_level(),
                    engine.planned_validation_in(reads, &actual_key),
                )
            })?;
            providers.insert(crate::output_group_info::PROVIDER_ID.to_owned(), value);
        }
        // An output-file target's OutputGroupInfo is its generating rule's
        // `_validation` group, the set itself (OutputFileConfiguredTarget.
        // java:109-118; the configuration follows the generating rule's
        // transition, Self::artifacts), present only when non-empty.
        if let Target::Output(generating, _) = &target {
            let owner = ConfiguredTargetKey::new(generating.label.clone(), edge_config);
            if let Some(set) = cx.engine().planned_validation_in(reads, &owner) {
                providers.insert(
                    crate::output_group_info::PROVIDER_ID.to_owned(),
                    crate::output_group_info::freeze_validation(set)?,
                );
            }
        }
        // InstrumentedFilesInfo.EMPTY (coverage disabled): filegroup
        // and genrule add it (Filegroup.java:63-108,
        // GenRuleBase.java:234-239); an output file answers with its
        // generating rule's or EMPTY (OutputFileConfiguredTarget.java:100-107).
        // In a coverage configuration RuleConfiguredTargetBuilder also
        // adds InstrumentedFilesCollector.forwardAll to every rule
        // without InstrumentedFilesInfo or ToolchainInfo
        // (RuleConfiguredTargetBuilder.java:179-186); every such
        // collected value is unmodelled: present, members explicit.
        let coverage = cx
            .engine()
            .configurations
            .get(edge_config)
            .native
            .collect_code_coverage;
        let instrumented = match &target {
            Target::Rule(rule) if coverage => {
                is_rule && !providers.contains_key(crate::toolchain_info::PROVIDER_ID)
            }
            Target::Rule(rule) => {
                matches!(rule.kind, RuleKind::Filegroup | RuleKind::Genrule)
            }
            Target::Output(..) => true,
            Target::Source(_) => false,
        };
        if instrumented && !providers.contains_key(crate::instrumented_files::PROVIDER_ID) {
            // A coverage configuration's rules carry their collected (or
            // forwarded) provider already (commit_native_target,
            // crate::analysis); an output file answers with its
            // generating rule's.
            let generated = match &target {
                Target::Output(generating, _) if coverage => reads.provider(
                    &ConfiguredTargetKey::new(generating.label.clone(), edge_config),
                    crate::instrumented_files::PROVIDER_ID,
                ),
                _ => None,
            };
            let info = match generated {
                Some(info) => info,
                None => crate::instrumented_files::empty_frozen()?,
            };
            providers.insert(crate::instrumented_files::PROVIDER_ID.to_owned(), info);
        }
        // The one shared Target value of this configured target
        // (N55), keyed as Bazel keys the configured target: a rule
        // or alias edge by the POST-DELEGATION configuration (a
        // rule transition delegates to the transitioned key,
        // TargetAndConfigurationProducer.java:244-251, so edges
        // whose pre-transition configurations converge share one
        // instance), a source file or package group by the label
        // with NO configuration (isConfigurable() false,
        // InputFile.java:88-90, PackageGroup.java:166-168: one
        // null-configuration configured target serves every
        // consumer), an output file by the generating rule's
        // (post-transition) configuration. An alias edge (its own
        // AliasConfiguredTarget) and an exec-configured rule edge
        // stay their own instances.
        let identity_config = if forwarded.is_some() {
            // The alias edge itself keeps the edge's
            // configuration (its own AliasConfiguredTarget).
            Some(cx.engine().delegated_config(&dependency, edge_config))
        } else {
            match &target {
                Target::Source(_) => None,
                Target::Rule(rule) if matches!(rule.kind, RuleKind::PackageGroup(_)) => None,
                Target::Output(rule, _) => Some(cx.engine().delegated_config(
                    &ConfiguredTargetKey::new(rule.label.clone(), edge_config),
                    edge_config,
                )),
                _ => Some(cx.engine().delegated_config(&dependency, edge_config)),
            }
        };
        let identity = cx.identity((label.clone(), identity_config), &mut || {
            let provider_keys = reads.provider_keys(&actual_key).unwrap_or_default();
            std::sync::Arc::new(analysis::dependency_target_data(
                &label.to_string(),
                &actual.to_string(),
                &files,
                matches!(target, Target::Source(_)),
                is_rule,
                matches!(&target, Target::Rule(rule) if matches!(rule.kind, RuleKind::PackageGroup(_))),
                matches!(&target, Target::Rule(rule) if matches!(rule.kind, RuleKind::Filegroup)),
                &providers,
                &provider_keys,
                &runfiles,
            ).with_rule_class(match &target {
                Target::Rule(rule) if !matches!(rule.kind, RuleKind::PackageGroup(_)) => Some(rule.rule_class_name()),
                _ => None,
            }))
        });
        Ok(DependencyTarget::new(analysis::DependencyView {
            label: actual.to_string(),
            files,
            is_source: matches!(target, Target::Source(_)),
            is_rule,
            is_package_group: matches!(&target, Target::Rule(rule) if matches!(rule.kind, RuleKind::PackageGroup(_))),
            is_filegroup: matches!(&target, Target::Rule(rule) if matches!(rule.kind, RuleKind::Filegroup)),
            providers,
            provider_keys: reads.provider_keys(&actual_key).unwrap_or_default(),
            runfiles,
            rule_class: match &target {
                Target::Rule(rule) if !matches!(rule.kind, RuleKind::PackageGroup(_)) => {
                    Some(rule.rule_class_name().to_owned())
                }
                _ => None,
            },
            identity,
        }))
    }

    /// The pure compute of one custom rule (P1: no threads yet; the types
    /// enforce the boundary for P3's workers). Filesystem-free: it never
    /// touches the engine, planning state or the coordinator's maps.
    fn compute_target(snapshot: ComputeSnapshot) -> (ComputeSnapshot, ComputeOutcome) {
        let outputs = analysis::ConfiguredOutputs {
            output_root: &snapshot.output_root,
            action_owner: &snapshot.action_owner,
            action_env: snapshot.action_env.clone(),
            runfiles: snapshot.runfiles,
            path_mapping: snapshot.path_mapping.clone(),
            loaded_functions: Some(&snapshot.loaded_functions),
            run_under: snapshot.run_under.clone(),
            allow_analysis_failures: snapshot.allow_analysis_failures,
            evaluating_for_analysis_test: snapshot.evaluating_for_analysis_test,
            retain_actions: snapshot.retain_actions,
            tool_configuration: snapshot.tool_configuration,
            views_key: Some(&snapshot.views_key),
            prerequisite_failures: snapshot.prerequisite_failures.clone(),
        };
        crate::platforms::take_deferred_read();
        let (analyzed, printed) = analysis::analyze_buffered(
            &snapshot.rule,
            &snapshot.dependency_targets,
            snapshot.repositories.clone(),
            &outputs,
        );
        let platform_read = crate::platforms::take_deferred_read();
        // B61: the targets whose views it asked for (crate::target_views).
        let wanted_views = if analyzed
            .as_ref()
            .is_err_and(|error| crate::target_actions::needs_views(error))
        {
            crate::target_actions::take_wanted()
        } else {
            Vec::new()
        };
        (
            snapshot,
            ComputeOutcome {
                analyzed,
                wanted_views,
                printed,
                runfiles: None,
                outputs_checked: None,
                delta: None,
                platform_read,
                streamed: false,
            },
        )
    }

    /// The dependencies of a Starlark rule's planning, as prepare views
    /// them (P1's prepare_target, factored out for P3's readiness check,
    /// which must name exactly what prepare reads): each with the
    /// configuration of its edge, its key in the implementation's
    /// dependency map and its attribute; the attribute aspects of the
    /// edges; the target's exec-group contexts.
    fn custom_dependencies(
        &mut self,
        rule: &Rule,
        key: &ConfiguredTargetKey,
        edges: &[Edge],
        exec_config: ConfigId,
    ) -> Result<CustomDependencies, String> {
        Self::custom_dependencies_in(self, rule, key, edges, exec_config)
    }

    /// [`Self::custom_dependencies`] over a lookup context (S2).
    fn custom_dependencies_in<C: prepare::Lookup + ?Sized>(
        cx: &mut C,
        rule: &Rule,
        key: &ConfiguredTargetKey,
        edges: &[Edge],
        exec_config: ConfigId,
    ) -> Result<CustomDependencies, String> {
        let config = key.config;
        // Resolved dependencies only: `$config_dependencies` is never a
        // prerequisite (DependencyResolutionHelpers.java:408-416). The
        // resolved toolchain implementations are dependencies too
        // (their ToolchainInfo files are action inputs).
        // Each dependency with the configuration of its edge and its
        // key in the implementation's dependency map
        // (analysis::dependency_key).
        let mut dependency_labels: Vec<(Label, ConfigId, String, String)> = Vec::new();
        // N58: attribute aspects of the rule's edges, by resolved label
        // (attr(aspects = [...]) propagation; an aspect list resolves to
        // its definitions once).
        let mut edge_aspects: BTreeMap<
            String,
            Vec<std::sync::Arc<crate::aspects::AspectDefinition>>,
        > = BTreeMap::new();
        for edge in edges {
            let label = cx.engine().resolve_rule_src(rule, &edge.label)?;
            if let Some(spec) = rule
                .custom
                .as_ref()
                .and_then(|custom| custom.schema.get(&edge.attribute))
                && !spec.declaration.aspects.is_empty()
            {
                let aspects = cx.attribute_aspects(rule, &spec.declaration.aspects)?;
                let entry = edge_aspects.entry(edge.attribute.clone()).or_default();
                for aspect in aspects {
                    if !entry.iter().any(
                        |known: &std::sync::Arc<crate::aspects::AspectDefinition>| {
                            known.descriptor == aspect.descriptor
                        },
                    ) {
                        entry.push(aspect);
                    }
                }
            }
            if rule
                .custom
                .as_ref()
                .is_some_and(|custom| custom.split_dependencies.contains_key(&edge.attribute))
            {
                continue;
            }
            let (edge_config, map_key) = match &edge.cfg {
                EdgeCfg::Target => {
                    (config, analysis::dependency_key(&label.to_string(), false))
                }
                EdgeCfg::Exec(None) => (
                    exec_config,
                    analysis::dependency_key(&label.to_string(), true),
                ),
                // A named exec group's configuration (N35); the
                // transition is a no-op without toolchain contexts.
                EdgeCfg::Exec(Some(group)) => (
                    cx.engine().group_exec_configurations
                        .get(&(key.clone(), group.clone()))
                        .copied()
                        .unwrap_or(config),
                    analysis::dependency_key(&label.to_string(), true),
                ),
                EdgeCfg::NoConfig => (
                    cx.no_config()?,
                    analysis::metadata_dependency_key(&label.to_string()),
                ),
                EdgeCfg::Starlark(attribute) => (
                    cx.engine().edge_configs
                        .get(key)
                        .and_then(|configs| configs.get(attribute))
                        .filter(|branches| branches.len() == 1 && branches[0].0.is_empty())
                        .map(|branches| branches[0].1)
                        .ok_or_else(|| {
                            format!(
                                "internal error: no transitioned configuration for {} attribute {attribute}",
                                rule.label
                            )
                        })?,
                    analysis::transition_dependency_key(&label.to_string(), attribute),
                ),
            };
            dependency_labels.push((label, edge_config, map_key, edge.attribute.clone()));
        }
        if let Some(custom) = &rule.custom {
            for (name, split) in custom.split_dependencies.iter() {
                dependency_labels.extend(
                    split
                        .prerequisites
                        .iter()
                        .map(|p| (p.label.clone(), p.config, p.map_key.clone(), name.clone())),
                );
            }
        }
        let mut add_target = |label: Label| {
            let map_key = label.to_string();
            if !dependency_labels
                .iter()
                .any(|(_, _, seen, _)| *seen == map_key)
            {
                dependency_labels.push((label, config, map_key, String::new()));
            }
        };
        let target_exec_groups = cx.engine().exec_group_contexts.get(key).cloned();
        for context in std::iter::once(cx.engine().toolchain_contexts.get(key).map(Arc::as_ref))
            .chain(
                target_exec_groups
                    .iter()
                    .flat_map(|groups| groups.groups.iter().map(|group| group.context.as_ref())),
            )
            .flatten()
        {
            // B13c: a toolchain dependency keyed by an execution platform
            // has no dependency view (views are per label and
            // configuration); the consumer reads its providers by key
            // (Self::load_toolchain_context) and waits for it by key
            // (the requirement lists: Self::toolchain_dependency_keys).
            if context.key_exec_platform.is_some() {
                continue;
            }
            for implementation in context.resolved_labels() {
                add_target(implementation);
            }
        }
        // The target's exec_compatible_with constraint values
        // (ctx.attr.exec_compatible_with), analyzed by its toolchain
        // resolution, and its configured target_compatible_with
        // prerequisites (ctx.attr.target_compatible_with), analyzed by
        // its compatibility check.
        if let Some(custom) = &rule.custom {
            for name in ["exec_compatible_with", "target_compatible_with"] {
                for text in custom.declaration.builtin.target.labels(name) {
                    add_target(cx.engine().resolve_rule_src(rule, &text)?);
                }
            }
        }
        Ok(CustomDependencies {
            labels: dependency_labels,
            edge_aspects,
            exec_groups: target_exec_groups,
        })
    }

    /// Phase 1 of one plan entry (the P1 split of plan_target): compute
    /// the coordinator-side context and the owned snapshot of the target's
    /// analysis. Coordinator-only by construction (reads the engine and
    /// planning state, never runs an implementation).
    fn prepare_target(
        &mut self,
        state: &mut ActionPlanning,
        key: &ConfiguredTargetKey,
        rule: &Rule,
        configured: &mut ConfiguredNodes,
    ) -> Result<PreparedTarget, String> {
        if matches!(rule.kind, RuleKind::Custom) {
            // S2: one prepare for the coordinator and the prepare threads.
            return Self::prepare_custom(
                &mut prepare::CoordPrepare {
                    engine: self,
                    state,
                    configured,
                },
                key,
                rule,
            );
        }
        // Repository closures are inputs to execution-time manifest content,
        // not provider analysis. Cquery retains the real RepositorySet and
        // semantic support Files but never renders those manifests.
        let execution_plan = !self.semantic_only();
        let top = self.configurations.top();
        let main_ignored = self.ignored("")?;
        let ActionPlanning { repositories, .. } = state;
        // The rule's dependency edges, built once per prepare (W1a).
        let edges = self.rule_edges(rule, key.config);
        let custom_rule = matches!(rule.kind, RuleKind::Custom);
        // The transitive repositories of this configured target: its own and
        // those of every (configured) dependency edge. A Starlark rule
        // computes them from its resolved dependencies and toolchains below
        // instead; this loop only reads planning state, so it is skipped
        // there (W1a).
        let mut transitive: BTreeSet<String> = if execution_plan {
            BTreeSet::from([rule.label.repository.to_string()])
        } else {
            BTreeSet::new()
        };
        if !custom_rule && execution_plan {
            let reads = MapReads {
                repositories: Some(&*repositories),
                ..MapReads::default()
            };
            self.native_transitive_in(&reads, rule, key, &edges, &mut transitive);
        }
        let key = key.clone();
        let config = key.config;
        let output_root = self.configurations.output_root(config);
        // BuildConfigurationValue.getActionEnvironment of the target's
        // configuration (SHELL_ACTION_ENV; crate::action_env).
        let action_env = Arc::new(self.configurations.get(config).native.action_environment());
        let action_owner = key.action_owner(top);
        self.console_owners.insert(
            action_owner.clone(),
            crate::action_console::owner(&crate::action_console::OwnerParts {
                label: &key.label.to_string(),
                location: rule.location.as_deref(),
                target_kind: &format!("{} rule", rule.rule_class_name()),
                aspects: &[],
                tool: self.configurations.get(config).native.is_exec,
                configuration: &config.to_string(),
            }),
        );
        self.aquery_owner(&action_owner, &key, Vec::new);
        // The configuration of the target's exec-transition edges.
        let exec_config = self
            .exec_configurations
            .get(&key)
            .copied()
            .unwrap_or(config);
        if matches!(rule.kind, RuleKind::PackageGroup(_)) {
            return Ok(PreparedTarget {
                key,
                config,
                output_root,
                action_env,
                action_owner,
                exec_config,
                main_ignored,
                transitive: intern_repositories(transitive),
                kind: PreparedKind::PackageGroup,
            });
        }
        Ok(PreparedTarget {
            key,
            config,
            output_root,
            action_env,
            action_owner,
            exec_config,
            main_ignored,
            transitive: intern_repositories(transitive),
            kind: PreparedKind::Native,
        })
    }

    /// [`Self::prepare_target`] of a Starlark rule, over a context: the
    /// coordinator's ([`prepare::CoordPrepare`]) or a prepare thread's
    /// ([`prepare::SharedPrepare`], S2) — one code path.
    fn prepare_custom<C: prepare::PrepareCx>(
        cx: &mut C,
        key: &ConfiguredTargetKey,
        rule: &Rule,
    ) -> Result<PreparedTarget, String> {
        let engine = cx.engine();
        // Repository closures are inputs to execution-time manifest content,
        // not provider analysis. Cquery retains the real RepositorySet and
        // semantic support Files but never renders those manifests.
        let execution_plan = !engine.semantic_only();
        let top = engine.configurations.top();
        let main_ignored = engine.ignored("")?;
        // The rule's dependency edges, built once per prepare (W1a).
        let edges = engine.rule_edges(rule, key.config);
        let key = key.clone();
        let config = key.config;
        let output_root = engine.configurations.output_root(config);
        // BuildConfigurationValue.getActionEnvironment of the target's
        // configuration (SHELL_ACTION_ENV; crate::action_env).
        let action_env = Arc::new(
            engine
                .configurations
                .get(config)
                .native
                .action_environment(),
        );
        let action_owner = key.action_owner(top);
        let owner = crate::action_console::owner(&crate::action_console::OwnerParts {
            label: &key.label.to_string(),
            location: rule.location.as_deref(),
            target_kind: &format!("{} rule", rule.rule_class_name()),
            aspects: &[],
            tool: engine.configurations.get(config).native.is_exec,
            configuration: &config.to_string(),
        });
        // The configuration of the target's exec-transition edges.
        let exec_config = engine
            .exec_configurations
            .get(&key)
            .copied()
            .unwrap_or(config);
        cx.note_owner(&action_owner, owner, &key);
        let dependency_key = |label: Label| ConfiguredTargetKey::new(label, config);
        let mut dependency_targets = BTreeMap::new();
        let CustomDependencies {
            labels: dependency_labels,
            edge_aspects,
            exec_groups: target_exec_groups,
        } = Self::custom_dependencies_in(cx, rule, &key, &edges, exec_config)?;
        let mut transitive: BTreeSet<String> = BTreeSet::new();
        if execution_plan {
            transitive.insert(rule.label.repository.to_string());
            for (label, edge_config, _, _) in &dependency_labels {
                transitive.extend(cx.engine().dependency_repositories_in(
                    cx.reads(),
                    label.clone(),
                    Some(*edge_config),
                ));
            }
            // The toolchain dependencies keyed by an execution platform
            // (not among the dependency labels: B13c).
            for dependency in cx.engine().toolchain_dependency_keys(&key) {
                if dependency.exec_platform.is_some() {
                    transitive.extend(
                        cx.engine()
                            .toolchain_dependency_repositories_in(cx.reads(), &dependency),
                    );
                }
            }
            cx.engine()
                .config_condition_transitive_in(cx.reads(), rule, config, &mut transitive);
        }
        if !edge_aspects.is_empty() {
            cx.spread_edges(
                dependency_labels
                    .iter()
                    .filter_map(|(label, edge_config, _, attribute)| {
                        let aspects = edge_aspects.get(attribute)?;
                        (!aspects.is_empty())
                            .then(|| (label.clone(), *edge_config, aspects.clone()))
                    })
                    .collect(),
            );
        }
        for (label, edge_config, map_key, attribute) in dependency_labels {
            let aspects = edge_aspects.get(&attribute).cloned().unwrap_or_default();
            // The readers' condition (analysis::attribute_dependency_key):
            // the attribute declares aspects; split attributes keep their
            // own keys.
            let with_aspects = rule.custom.as_ref().is_some_and(|custom| {
                !custom.split_dependencies.contains_key(&attribute)
                    && custom
                        .schema
                        .get(&attribute)
                        .is_some_and(|spec| !spec.declaration.aspects.is_empty())
            });
            let view = cx.edge_view(rule, &label, edge_config, aspects)?;
            // B62: the transitive repositories of the edge's aspect
            // applications (their own dependencies and toolchains,
            // crate::aspect_repositories) are the target's too.
            if execution_plan
                && let Some(repositories) = crate::aspect_repositories::of(&view.providers)
            {
                transitive.extend(repositories.iter().cloned());
            }
            if with_aspects {
                // The attribute's own view (analysis::aspect_dependency_key);
                // under the plain key only when no attribute without the
                // aspects names the target.
                dependency_targets
                    .entry(map_key.clone())
                    .or_insert_with(|| view.clone());
                dependency_targets
                    .insert(analysis::aspect_dependency_key(&map_key, &attribute), view);
            } else {
                dependency_targets.insert(map_key, view);
            }
        }
        // Prerequisite validation runs here, before the snapshot (and
        // so before the compute, which may run on another thread in
        // P3): a speculative implementation never fetches in a build
        // that sequentially stopped at this error (review follow-up).
        // In a configuration that allows analysis failures they are the
        // target's suppressed errors (ConfiguredOutputs.prerequisite_failures),
        // without their location prefix (an AnalysisFailure's message is the
        // event's).
        let mut prerequisite_failures = Vec::new();
        if let Err(errors) = cx.prerequisite_errors(rule, &key, exec_config, &dependency_targets) {
            let allowed = cx
                .engine()
                .configurations
                .get(config)
                .native
                .value("allow_analysis_failures")
                == Some(crate::configuration::OptionValue::Bool(true));
            if !allowed || !crate::analysis_failures::suppressible(&errors) {
                return Err(errors);
            }
            // RuleContext.getSuppressedErrorMessages: the attribute error's
            // own message, without the `in ATTR attribute of KIND rule L: `
            // context of the reported event.
            let prefix = rule
                .location
                .as_deref()
                .map(|location| format!("{location}: "));
            let context = format!(
                " rule {}: ",
                crate::rule_declarations::canonical_form(&rule.label)
            );
            prerequisite_failures = errors
                .lines()
                .map(|line| {
                    let line = prefix
                        .as_deref()
                        .and_then(|prefix| line.strip_prefix(prefix))
                        .unwrap_or(line);
                    match line.find(&context) {
                        Some(at) if line.starts_with("in ") => &line[at + context.len()..],
                        _ => line,
                    }
                    .to_owned()
                })
                .collect();
        }
        // Everything below reads the engine and the planning state only.
        let engine = cx.engine();
        let reads = cx.reads();
        // ctx.target_platform_has_constraint: a toolchain-resolving
        // rule sees its target platform; a deferred default host
        // platform is resolved only when the implementation asks,
        // then the (side-effect free) analysis runs again.
        let mut analyzed_rule = rule.clone();
        let mut action_execution = Vec::new();
        let uses_toolchains =
            uses_toolchain_resolution(rule) && !engine.empty_configuration_rules.contains(&key);
        let target = dependency_key(
            engine
                .configurations
                .get(config)
                .native
                .target_platform()
                .clone(),
        );
        if let Some(custom) = analyzed_rule.custom.as_mut() {
            // The configuration's C++ options (subrule ctx.fragments.cpp).
            // The target's own configuration: an exec configuration
            // carries the exec transition's compilation mode
            // (--host_compilation_mode) and strip=always
            // (crate::config_registry::exec_transition).
            custom.cpp = crate::custom_rule::CppConfigurationView::of(
                &engine.configurations.get(config).native,
            );
            let platform = cx.platform(&target);
            if order_audit::enabled() {
                order_audit::note_platform_read(&target, matches!(platform, Some(Ok(_))));
            }
            custom.target_platform = match platform {
                _ if !uses_toolchains => crate::platforms::TargetPlatform::Absent,
                Some(Ok(platform)) => crate::platforms::TargetPlatform::Resolved(platform.clone()),
                _ => crate::platforms::TargetPlatform::Deferred,
            };
            // ResolvedToolchainContext.load (analysis/ResolvedToolchainContext.java:48-110)
            // with ConfiguredTargetFunction.java:348-366: the
            // ToolchainInfo of each resolved implementation (through
            // an alias), else TargetNotToolchainException.
            // RuleContext.fromToolchains (analysis/RuleContext.java:914-924):
            // the TemplateVariableInfo (`ctx.var`) of the resolved
            // toolchains of every ToolchainCollection context
            // (ResolvedToolchainContext.load, :56-85), default first.
            let mut template_variables = Vec::new();
            if uses_toolchains {
                let exec_groups = target_exec_groups.clone().unwrap_or_default();
                let target_description = format!(
                    "{} rule {}",
                    rule.rule_class_name(),
                    crate::rule_declarations::canonical_form(&rule.label)
                );
                for context in std::iter::once(engine.toolchain_contexts.get(&key).map(Arc::as_ref))
                    .chain(
                        exec_groups
                            .groups
                            .iter()
                            .map(|group| group.context.as_ref()),
                    )
                    .flatten()
                {
                    for (_, implementation) in &context.resolved {
                        if let Some(variables) = reads
                            .provider(
                                &context.implementation_key(implementation.clone(), config),
                                crate::template_variable_info::PROVIDER_ID,
                            )
                            .and_then(|provider| {
                                crate::template_variable_info::variables(provider.value())
                            })
                        {
                            template_variables.push(variables);
                        }
                    }
                }
                let default = engine.load_toolchain_context(
                    rule,
                    config,
                    engine.toolchain_contexts.get(&key).map(Arc::as_ref),
                    &target_description,
                    reads,
                )?;
                let mut groups = Vec::new();
                for group in &exec_groups.groups {
                    let toolchains = if group.builtin_only {
                        crate::exec_groups::GroupToolchains::BuiltinOnly
                    } else {
                        crate::exec_groups::GroupToolchains::Resolved(Arc::new(
                            engine.load_toolchain_context(
                                rule,
                                config,
                                group.context.as_ref(),
                                &target_description,
                                reads,
                            )?,
                        ))
                    };
                    groups.push((group.name.clone(), toolchains));
                }
                // ctx.toolchains (StarlarkRuleContext.java:877-898):
                // under automatic exec groups the requested types of the
                // automatic groups, each resolved in its own group
                // (RuleContext.getToolchainInfo, :1132-1150).
                custom.toolchains = Some(Arc::new(if exec_groups.use_auto_exec_groups {
                    let mut merged = crate::toolchain_info::ToolchainContextData {
                        target_description: target_description.clone(),
                        requested: Vec::new(),
                        toolchains: BTreeMap::new(),
                        repositories: engine.repositories.clone(),
                    };
                    for (name, toolchains) in &groups {
                        if let crate::exec_groups::GroupToolchains::Resolved(data) = toolchains
                            && crate::exec_groups::is_automatic(name)
                        {
                            for entry in &data.requested {
                                if !merged.requested.contains(entry) {
                                    merged.requested.push(entry.clone());
                                }
                            }
                            for (type_label, info) in &data.toolchains {
                                merged
                                    .toolchains
                                    .entry(type_label.clone())
                                    .or_insert_with(|| info.clone());
                            }
                        }
                    }
                    merged
                } else {
                    default
                }));
                custom.exec_groups = Some(Arc::new(crate::exec_groups::ExecGroupsData {
                    target_description,
                    groups,
                }));
                custom.use_auto_exec_groups = exec_groups.use_auto_exec_groups;
                let mut action_groups = vec![(
                    crate::exec_groups::DEFAULT_EXEC_GROUP_NAME.to_owned(),
                    Vec::new(),
                )];
                action_groups.extend(
                    exec_groups
                        .groups
                        .iter()
                        .map(|group| (group.name.clone(), group.types.clone())),
                );
                custom.action_exec_groups = crate::exec_groups::ActionExecGroups {
                    groups: Some(action_groups),
                    use_auto_exec_groups: exec_groups.use_auto_exec_groups,
                    subrule: None,
                    executions: Arc::from([]),
                };
            } else {
                // No ToolchainCollection (RuleContext.getToolchainContexts
                // is null); RuleContext.useAutoExecGroups still applies to
                // the actions' toolchain parameter.
                let use_auto = engine.use_auto_exec_groups(rule, config)?;
                custom.toolchains = None;
                custom.exec_groups = None;
                custom.use_auto_exec_groups = use_auto;
                custom.action_exec_groups = crate::exec_groups::ActionExecGroups {
                    groups: None,
                    use_auto_exec_groups: use_auto,
                    subrule: None,
                    executions: Arc::from([]),
                };
            }
            action_execution = engine.action_execution_table(
                rule,
                &key,
                target_exec_groups.as_ref().filter(|_| uses_toolchains),
            )?;
            // Each action's key takes its exec group's execution
            // (crate::shared_actions).
            custom.action_exec_groups.executions = Arc::from(action_execution.as_slice());
            // The configured target's own key and configuration (an
            // exec, no-config or Starlark-transitioned configuration
            // included), never a build-global one.
            custom.surface = Arc::new(engine.ctx_surface(
                rule,
                config,
                &output_root,
                match cx.platform(&target) {
                    Some(Ok(platform)) => crate::platforms::TargetPlatform::Resolved(platform),
                    _ => crate::platforms::TargetPlatform::Deferred,
                },
                template_variables,
            ));
        }
        // print() output of a discarded attempt is dropped: Bazel
        // runs the implementation once, after its target platform is
        // known.
        let loaded_functions = engine.loaded_functions.clone();
        // The compute boundary (review §1.7): everything below runs
        // from this owned snapshot, coordinator-free.
        let snapshot = ComputeSnapshot {
            rule: analyzed_rule,
            dependency_targets,
            output_root: output_root.clone(),
            action_owner: action_owner.clone(),
            action_env: action_env.clone(),
            runfiles: engine.configured_runfiles_options(config),
            path_mapping: crate::path_mapping::Policy::of(
                &engine.configurations.get(config).native,
            ),
            loaded_functions,
            repositories: engine.repositories.clone(),
            run_under: engine.run_under_dependency_key(config),
            allow_analysis_failures: engine
                .configurations
                .get(config)
                .native
                .value("allow_analysis_failures")
                == Some(crate::configuration::OptionValue::Bool(true)),
            evaluating_for_analysis_test: engine
                .configurations
                .get(config)
                .native
                .evaluating_for_analysis_test,
            // The targets an analysis test of the request names, and every
            // target of an analysis test's own configuration (a testing
            // aspect that propagates reads `target.actions` of the subject's
            // dependencies, B32).
            retain_actions: engine.retains_actions(&rule.label, config),
            tool_configuration: engine.configurations.get(config).native.is_exec,
            views_key: key.clone(),
            prerequisite_failures,
        };
        Ok(PreparedTarget {
            key,
            config,
            output_root,
            action_env,
            action_owner,
            exec_config,
            main_ignored,
            transitive: intern_repositories(transitive),
            kind: PreparedKind::Custom(Box::new(CustomPrepared {
                snapshot,
                action_execution,
            })),
        })
    }

    /// Phase 3 of one plan entry (the P1 split of plan_target): apply the
    /// prepared target and its compute outcome to the planning state, in
    /// the same order the sequential engine did (byte-identical output).
    /// Coordinator-only: every state mutation and every stdout/stderr
    /// write of a planned target happens here or in the phases below.
    fn commit_target(
        &mut self,
        state: &mut ActionPlanning,
        configured: &mut ConfiguredNodes,
        rule: &Arc<Rule>,
        prepared: PreparedTarget,
        computed: Option<ComputeOutcome>,
    ) -> Result<(), String> {
        let PreparedTarget {
            key,
            config,
            output_root,
            action_env,
            action_owner,
            exec_config,
            main_ignored,
            transitive,
            kind,
        } = prepared;
        // The transitive repositories of the configured target (Starlark
        // rules' refined closure; both sequential inserts collapse to
        // this final value, and only later targets read it).
        if !self.semantic_only() {
            state
                .repositories
                .insert(key.clone(), Arc::clone(&transitive));
        }
        match kind {
            PreparedKind::PackageGroup => {
                let ActionPlanning {
                    dry,
                    custom_providers,
                    ..
                } = state;
                let node = self.resolve_group(&rule.label, &mut Vec::new())?;
                let info = starlark::environment::Module::with_temp_heap(|module| {
                    let value = package_specification::alloc_info(&module.heap(), node);
                    module.set("__info", value);
                    let frozen = module.freeze().map_err(|error| {
                        format!("cannot freeze package group provider: {error:?}")
                    })?;
                    frozen.get("__info").map_err(|error| error.to_string())
                })?;
                custom_providers.insert(
                    key.clone(),
                    BTreeMap::from([(package_specification::PROVIDER_ID.to_owned(), info)]),
                );
                dry.insert(key, Arc::default());
                return Ok(());
            }
            PreparedKind::Custom(custom) => {
                let custom = *custom;
                self.commit_custom_target(
                    state,
                    configured,
                    key,
                    config,
                    output_root,
                    action_owner,
                    main_ignored,
                    transitive,
                    rule,
                    custom.snapshot,
                    custom.action_execution,
                    computed.expect("custom target computed"),
                )?;
                return Ok(());
            }
            PreparedKind::Native => {}
        }
        self.commit_native_target(
            state,
            configured,
            rule,
            key.clone(),
            config,
            output_root,
            action_env,
            action_owner,
            exec_config,
            main_ignored,
        )?;
        self.commit_native_instrumented(state, rule, &key, config)
    }

    /// A native rule's InstrumentedFilesInfo in a coverage configuration
    /// (docs/COVERAGE.md): filegroup collects from `srcs` and `data`
    /// (Filegroup.java:63-81), genrule its `srcs` local sources
    /// (GenRuleBase.java:236-238; no baseline coverage action natively),
    /// every other rule forwardAll over its non-tool attribute edges
    /// (RuleConfiguredTargetBuilder.java:179-186). An alias forwards its
    /// actual's providers (commit_native_target).
    fn commit_native_instrumented(
        &mut self,
        state: &mut ActionPlanning,
        rule: &Rule,
        key: &ConfiguredTargetKey,
        config: ConfigId,
    ) -> Result<(), String> {
        let native = &self.configurations.get(config).native;
        if !native.collect_code_coverage
            || forwards(rule)
            || matches!(rule.kind, RuleKind::PackageGroup(_))
        {
            return Ok(());
        }
        let instrumenting = crate::coverage::Instrumenting::of(&native.instrumentation);
        if state.custom_providers.get(key).is_some_and(|providers| {
            providers.contains_key(crate::instrumented_files::PROVIDER_ID)
                || providers.contains_key(crate::toolchain_info::PROVIDER_ID)
        }) {
            return Ok(());
        }
        let attributes: Option<&[&str]> = match rule.kind {
            RuleKind::Filegroup => Some(&["srcs", "data"]),
            RuleKind::Genrule => Some(&[]),
            _ => None,
        };
        let mut builder = crate::instrumented_files::Builder::default();
        for edge in self.rule_edges(rule, config) {
            if !matches!(edge.cfg, EdgeCfg::Target)
                || attributes.is_some_and(|names| !names.contains(&edge.attribute.as_str()))
            {
                continue;
            }
            let Ok(label) = self.resolve_rule_src(rule, &edge.label) else {
                continue;
            };
            let dep_key = match self.target(&label) {
                Ok(Target::Output(generating, _)) => {
                    ConfiguredTargetKey::new(generating.label.clone(), config)
                }
                _ => ConfiguredTargetKey::new(label, config),
            };
            let collected = state
                .custom_providers
                .get(&dep_key)
                .and_then(|providers| providers.get(crate::instrumented_files::PROVIDER_ID))
                .and_then(|info| crate::instrumented_files::collected(info.value()));
            builder.add_from(collected.as_deref());
        }
        if matches!(rule.kind, RuleKind::Genrule)
            && instrumenting.includes(&rule.label.to_string(), false)
        {
            let mut local = Vec::new();
            for text in &rule.srcs {
                let label = self.resolve_rule_src(rule, text)?;
                let artifacts = self.artifacts(&label, config, &state.dry, &state.declared)?;
                local.extend(
                    artifacts
                        .iter()
                        .map(Artifact::file)
                        .filter(|file| file.is_source || instrumenting.generated_files),
                );
            }
            builder.set_local_sources(local);
        }
        let info = crate::instrumented_files::frozen(builder.build())?;
        state
            .custom_providers
            .entry(key.clone())
            .or_default()
            .insert(crate::instrumented_files::PROVIDER_ID.to_owned(), info);
        Ok(())
    }

    /// The target's own configuration's target platform, deferred by its
    /// prepare, in the snapshot of an analysis that asked for it
    /// (NEEDS_TARGET_PLATFORM).
    fn resolve_deferred_platform(
        &mut self,
        snapshot: &mut ComputeSnapshot,
        config: ConfigId,
        configured: &mut ConfiguredNodes,
    ) -> Result<(), String> {
        let platform = self.deferred_target_platform(config, configured)?;
        if let Some(custom) = snapshot.rule.custom.as_mut() {
            // A rule without toolchain resolution keeps its absent
            // platform (ctx.target_platform_has_constraint); the
            // configuration's platform serves `$(TARGET_CPU)`.
            if matches!(
                custom.target_platform,
                crate::platforms::TargetPlatform::Deferred
            ) {
                custom.target_platform =
                    crate::platforms::TargetPlatform::Resolved(platform.clone());
            }
            let mut surface = (*custom.surface).clone();
            surface.target_platform = crate::platforms::TargetPlatform::Resolved(platform);
            custom.surface = Arc::new(surface);
        }
        Ok(())
    }

    /// The commit of one custom rule (the tail of the split plan_target):
    /// prerequisite validation, the NEEDS_TARGET_PLATFORM retry (inline at
    /// the commit slot, review §1.7), print emission (review §1.8), and
    /// every planning-state insert of the analyzed target.
    #[allow(clippy::too_many_arguments)]
    fn commit_custom_target(
        &mut self,
        state: &mut ActionPlanning,
        configured: &mut ConfiguredNodes,
        key: ConfiguredTargetKey,
        config: ConfigId,
        output_root: String,
        action_owner: String,
        main_ignored: Arc<IgnoredSubdirectories>,
        transitive: Arc<BTreeSet<String>>,
        rule: &Rule,
        snapshot: ComputeSnapshot,
        action_execution: Vec<crate::exec_groups::ActionExecution>,
        computed: ComputeOutcome,
    ) -> Result<(), String> {
        let mut snapshot = snapshot;
        let mut outcome = computed;
        // The compute's sentinels, each answered at this commit slot and the
        // implementation run again here, in whatever order they come (a
        // retry may raise another: B61's views first, the deferred target
        // platform next). The aborted attempts' buffered lines are dropped
        // with them; the last run is the sequential evaluation and
        // reproduces its output exactly.
        let mut platform_resolved = false;
        let mut repository_retries = 0;
        let mut views_round = 0;
        while let Err(error) = &outcome.analyzed {
            if error.contains(crate::platforms::NEEDS_TARGET_PLATFORM) && !platform_resolved {
                // The target's own configuration's target platform.
                platform_resolved = true;
                self.resolve_deferred_platform(&mut snapshot, config, configured)?;
            } else if crate::repository_demand::is_needs_repository(error) && repository_retries < 8
            {
                // The no-demand guard aborted the compute (review §1.2):
                // here repository demand may fetch.
                repository_retries += 1;
            } else if crate::target_actions::needs_views(error) {
                // B61: it read the `Target.actions` of a target whose views
                // were not kept: they are filled (crate::engine::target_views).
                let error = error.clone();
                let wanted = std::mem::take(&mut outcome.wanted_views);
                let dependencies = &snapshot.dependency_targets;
                let filled = self.reader_fill_round(
                    &mut state.plan_state(),
                    configured,
                    &error,
                    wanted,
                    &|| target_views::unfilled(dependencies.values()),
                    views_round,
                );
                if let Err(error) = filled {
                    outcome.analyzed = Err(error);
                    break;
                }
                views_round += 1;
            } else {
                break;
            }
            let timer = crate::plan_timings::StageTimer::start(
                crate::plan_timings::PlanStage::CommitRetry,
                u64::MAX,
                0,
            );
            (snapshot, outcome) = Engine::compute_target(snapshot);
            timer.finish();
        }
        let ComputeOutcome {
            analyzed,
            wanted_views: _,
            printed,
            runfiles: precomputed,
            outputs_checked,
            delta: worker,
            platform_read: _,
            streamed,
        } = outcome;
        // The prefix, on the coordinator before the delta is built (its
        // first-need registrations follow it, as sequentially; written
        // already when streamed: BAZEL_RS_ANALYSIS_ORDER=genuine).
        let streamed = streamed || self.streamed_redo.as_ref() == Some(&key);
        for line in printed {
            if streamed {
                self.track_analysis_print();
            } else {
                self.note_analysis_print(&line);
            }
        }
        let mut analyzed = analyzed?;
        restricted_to_error(rule)?;
        self.check_transition_allowlist(rule, &key, configured)?;
        let (mut precomputed, mut outputs_checked) = (precomputed, outputs_checked);
        // S1: the delta its analysis worker built, unless one of its output
        // paths meets a producer another target registered since (or it
        // fell back); the compute is then run again here (a pure function
        // of the snapshot) for the coordinator's build.
        let started = crate::plan_timings::enabled().then(std::time::Instant::now);
        let recompute = |snapshot: &mut Option<ComputeSnapshot>| {
            let taken = snapshot
                .take()
                .expect("the snapshot is kept for the commit");
            // (The worker's compute registered the same actions, counted
            // with its effects: the analysis snapshot's plan-dependent
            // registrations count once.)
            let (kept, again) = crate::observed_fs::redone(|| Engine::compute_target(taken));
            *snapshot = Some(kept);
            again
        };
        let mut snapshot = Some(snapshot);
        // T2: a delta built ahead of its merge over provisional results
        // whose reads are stale now (a shared output's winner is another
        // target) is rebuilt here, like one meeting a producer.
        let stale = |state: &ActionPlanning, built: &delta::TargetDelta| {
            if built.reads_nothing() {
                return false;
            }
            let reader = state.artifact_index.turn;
            let merging = (reader as usize) < state.done;
            let check = delta::check_reads(
                &state.artifact_index.shared,
                built.all_reads(),
                reader,
                merging,
            );
            check != delta::ReadsCheck::Valid
        };
        // T3: a worker whose outputs met an earlier entry's kept the
        // analysis result for the rebuild here (no implementation run on
        // the cursor).
        let (built, mut kept) = match worker {
            Some(worker) => {
                let worker = *worker;
                (Some(worker.built), worker.kept)
            }
            None => (None, None),
        };
        // Task A (sweep): a contested reader's or a loser's delta is
        // merged with its producer ids rewritten (sweep::adopt) instead of
        // built again; what it cannot rewrite is built again below.
        let mut adopted = false;
        let mut adopted_delta = None;
        let built = match built {
            // At its turn only (every earlier entry merged, merges in plan
            // order: sweep::CanonicalReads), not committed ahead of it.
            Some(delta::Built::Delta(built))
                if sweep::enabled()
                    && self.frozen_walk.is_some()
                    && (state.artifact_index.turn as usize) < state.done =>
            {
                let meets = Self::delta_meets_producers(state, &built);
                let reader = state.artifact_index.turn;
                match sweep::adopt(state, built, reader, meets) {
                    // As built: the worker's delta.
                    Ok((delta, false)) => Some(delta::Built::Delta(delta)),
                    Ok((delta, true)) => {
                        adopted = true;
                        adopted_delta = Some(delta);
                        None
                    }
                    Err(kept_delta) => {
                        sweep::stat(sweep::S_FALLBACK, 1);
                        Some(match kept_delta {
                            Some(built) => delta::Built::Delta(built),
                            None => delta::Built::Consumed("sweep_fallback"),
                        })
                    }
                }
            }
            other => other,
        };
        let (worker_delta, reason) = match built {
            _ if adopted => (adopted_delta.take(), "sweep"),
            Some(delta::Built::Delta(built)) if stale(state, &built) => {
                delta::provisional_bump(1);
                drop_elsewhere(built);
                match kept.take() {
                    Some(kept) => {
                        (analyzed, precomputed, outputs_checked) = *kept;
                    }
                    None => {
                        analyzed = recompute(&mut snapshot).analyzed?;
                        (precomputed, outputs_checked) = (None, None);
                    }
                }
                (None, "provisional_stale")
            }
            Some(delta::Built::Delta(built)) if !Self::delta_meets_producers(state, &built) => {
                (Some(built), "worker")
            }
            Some(delta::Built::Delta(built)) => {
                drop_elsewhere(built);
                let reason = if kept.is_some() {
                    "meets_producer_kept"
                } else {
                    "meets_producer"
                };
                match kept.take() {
                    Some(kept) => {
                        (analyzed, precomputed, outputs_checked) = *kept;
                    }
                    None => {
                        analyzed = recompute(&mut snapshot).analyzed?;
                        (precomputed, outputs_checked) = (None, None);
                    }
                }
                (None, reason)
            }
            Some(delta::Built::Consumed(reason)) => {
                let again = recompute(&mut snapshot);
                analyzed = again.analyzed?;
                (precomputed, outputs_checked) = (None, None);
                (None, reason)
            }
            Some(delta::Built::Fallback(reason)) => (None, reason),
            None => (None, "coordinator"),
        };
        // The rest of the commit's inputs, for a delta built here.
        let verify_adopted = adopted && (sweep::verify() || delta::verify_delta());
        let platforms = if worker_delta.is_none() || delta::verify_delta() || verify_adopted {
            self.remote_platforms(rule, config, &action_execution)
        } else {
            delta::RemotePlatforms::undecided()
        };
        let runfiles_options = self.configured_runfiles_options(config);
        let commit = |analyzed, precomputed, outputs_checked| delta::CustomCommit {
            key: &key,
            rule,
            output_root: &output_root,
            action_owner: &action_owner,
            main_ignored: &main_ignored,
            transitive: &transitive,
            action_execution: &action_execution,
            platforms: &platforms,
            runfiles_options: &runfiles_options,
            analyzed,
            precomputed,
            outputs_checked,
        };
        let delta = match worker_delta {
            Some(mut built) if verify_adopted => {
                // BAZEL_RS_PARITY_VERIFY: built again as the T3 cursor
                // builds it (from the kept analysis, else computed again).
                let analysis = match kept.take() {
                    Some(kept) => Some(*kept),
                    None => recompute(&mut snapshot)
                        .analyzed
                        .ok()
                        .map(|analyzed| (analyzed, None, None)),
                };
                if let Some((analyzed, precomputed, outputs_checked)) = analysis {
                    let mut rebuilt =
                        self.build_delta(state, commit(analyzed, precomputed, outputs_checked));
                    sweep::compare(&key, &mut built, &mut rebuilt);
                    drop_elsewhere(rebuilt);
                }
                built
            }
            Some(built) => {
                if delta::verify_delta() {
                    // BAZEL_RS_VERIFY_DELTA: the delta built here, now, is
                    // the worker's.
                    let again = recompute(&mut snapshot);
                    if let Ok(analyzed) = again.analyzed {
                        let here = self.verify_build(state, commit(analyzed, None, None));
                        delta::compare_deltas(&key, &built, &here);
                    }
                }
                built
            }
            None => self.build_delta(state, commit(analyzed, precomputed, outputs_checked)),
        };
        // The kept analysis of a delta merged as built and the exec
        // groups' table (the cursor's: ~8% of its time dropping them).
        drop_elsewhere((snapshot, kept, action_execution));
        if order_audit::enabled() {
            order_audit::note_delta(reason);
        }
        let merged = self.merge_delta(state, &key, delta);
        if let Some(started) = started {
            parallel::note_delta(reason, started.elapsed());
        }
        merged
    }

    /// The commit of one native target (genrule, filegroup, platform
    /// providers, aliases; the tail of the split plan_target): the
    /// coordinator-side analysis of native rules, which P3 runs inline.
    #[allow(clippy::too_many_arguments)]
    fn commit_native_target(
        &mut self,
        state: &mut ActionPlanning,
        configured: &mut ConfiguredNodes,
        rule: &Rule,
        key: ConfiguredTargetKey,
        config: ConfigId,
        output_root: String,
        action_env: Arc<crate::action_env::ActionEnvironment>,
        action_owner: String,
        exec_config: ConfigId,
        main_ignored: Arc<IgnoredSubdirectories>,
    ) -> Result<(), String> {
        // genquery runs its query at analysis, before the commit borrows
        // the planning state (crate::engine::genquery).
        let genquery = match rule.kind {
            RuleKind::Native("genquery") => Some(self.genquery_output(rule)?),
            _ => None,
        };
        // starlark_doc_extract loads and documents its module at analysis
        // (crate::engine::starlark_doc_extract).
        let doc_extract = match rule.kind {
            RuleKind::Native("starlark_doc_extract") => {
                Some(self.starlark_doc_extract_output(rule, config, &state.dry, &state.declared)?)
            }
            _ => None,
        };
        let ActionPlanning {
            dry,
            custom_providers,
            provider_keys,
            runfiles_info,
            artifact_index,
            declared,
            producers,
            nodes,
            source_inputs,
            native_output_groups,
            validation,
            client_environment,
            status_client_environment,
            workspace_status,
            target_identities,
            views,
            input_groups,
            input_memos,
            listed_tree_actions,
            ..
        } = state;
        let dependency_key = |label: Label| ConfiguredTargetKey::new(label, config);
        // The transitive `_validation` group (native_results).
        let set = {
            let reads = MapReads {
                custom_providers: Some(&*custom_providers),
                validation: Some(&*validation),
                ..MapReads::default()
            };
            Self::native_validation_in(self, &reads, rule, config)
        };
        if let Some(set) = set {
            validation.insert(key.clone(), set);
        }
        // A native rule's source inputs join the index here (W1b
        // registration invariant); generated ones are registered already.
        // (Semantic commits, cquery: one input per File, `inputs_in`.)
        let mut inputs = self.inputs(rule, config, dry, declared)?;
        for artifact in &inputs {
            register_artifact(artifact_index, &artifact.file, artifact);
        }
        // The genrule's location map (LocationTemplateContext over
        // CommandHelper.getLabelMap, LocationExpander.buildLocationMap with
        // neither data nor collectSrcs; analysis/LocationExpander.java:393-485):
        // the `srcs` files under the label as written
        // (BazelGenRule.collectSources), the tool dependencies' executable
        // (else their files) and the outputs.
        let mut location_map = crate::location_expander::LocationMap::default();
        // CommandHelper.getLabelMap (analysis/CommandHelper.java:128-181):
        // the `srcs` and tool dependencies under their labels as written,
        // for heuristic_label_expansion only.
        let heuristic = native_bool(rule, "heuristic_label_expansion");
        let mut label_map = crate::location_expander::LocationMap::default();
        let mut tools = Vec::new();
        let mut tool_trees = Vec::new();
        // Target.actions of a genrule an analysis test can inspect
        // (crate::target_actions): its tools' files to run, in
        // CommandHelper's order (FilesToRunProvider.getFilesToRun: the
        // runfiles tree artifact among them).
        let retain_actions =
            matches!(rule.kind, RuleKind::Genrule) && self.retains_actions(&rule.label, config);
        let mut tool_files: Vec<File> = Vec::new();
        let mut template_variables: Vec<Vec<(String, String)>> = Vec::new();
        if let (RuleKind::Genrule, Some(native)) = (&rule.kind, &rule.native) {
            self.genrule_toolchains_errors(rule, config, configured, custom_providers)?;
            for src in &rule.srcs {
                let label = self.resolve_rule_src(rule, src)?;
                let artifacts = self.artifacts(&label, config, dry, declared)?;
                location_map.add(&label.to_string(), artifacts.iter().map(Artifact::file));
                if heuristic {
                    label_map.add(&label.to_string(), artifacts.iter().map(Artifact::file));
                }
            }
            // GenRuleBase.java:96-110 with CommandHelper (analysis/CommandHelper.java:128-181):
            // `tools` (exec configuration), `toolchains` and the resolved
            // toolchains (target configuration) are tool dependencies: their
            // files to build are action inputs, never $(SRCS); each maps the
            // label as written to its executable, else its files to build.
            // buildLocationMap adds `tools` again under the actual label too.
            let mut tool_dependencies: Vec<(Label, ConfigId, bool)> = native
                .labels("tools")
                .iter()
                .map(|text| Ok((self.resolve_rule_src(rule, text)?, exec_config, true)))
                .collect::<Result<_, String>>()?;
            for text in native.labels("toolchains") {
                tool_dependencies.push((self.resolve_rule_src(rule, &text)?, config, false));
            }
            if let Some(context) = self.toolchain_contexts.get(&key) {
                // B13c: tool dependencies are read per label and
                // configuration; a toolchain keyed by an execution platform
                // is an explicit gap.
                if let Some(platform) = context.key_exec_platform
                    && !context.resolved.is_empty()
                {
                    return Err(format!(
                        "{}: a genrule whose toolchains resolve for the execution platform {} (not its configuration's first execution platform) is not implemented in the native profile (configured targets keyed by their execution platform: B13c)",
                        crate::rule_declarations::canonical_form(&rule.label),
                        crate::rule_declarations::canonical_form(&platform.label()),
                    ));
                }
                for implementation in context.resolved_labels() {
                    tool_dependencies.push((implementation, config, false));
                }
            }
            for (label, edge_config, both_labels) in tool_dependencies {
                let mut artifacts = self.artifacts(&label, edge_config, dry, declared)?;
                let files = artifacts.iter().map(Artifact::file).collect::<Vec<_>>();
                let dependency = ConfiguredTargetKey::new(label.clone(), edge_config);
                let actual = self
                    .forwarded_actual(configured, &dependency)
                    .unwrap_or_else(|| label.clone());
                let target = self.target(&actual)?;
                let runfiles = dependency_runfiles(
                    &target,
                    &files,
                    runfiles_info.get(&ConfiguredTargetKey::new(actual.clone(), edge_config)),
                );
                let files_to_run = runfiles.files_to_run(&files);
                if retain_actions {
                    let listed = files_to_run.files();
                    match files_to_run.runfiles_tree() {
                        Some((index, tree)) => {
                            let index = index.min(listed.len());
                            tool_files.extend(listed[..index].iter().cloned());
                            tool_files.push(tree.clone());
                            tool_files.extend(listed[index..].iter().cloned());
                        }
                        None => tool_files.extend(listed.iter().cloned()),
                    }
                }
                // A tool with runfiles support also brings its runfiles
                // tree and its executable, which may be missing from its
                // files to build (CommandHelper.java:156-166): staged at
                // `<executable>.runfiles` like a Starlark action's tool
                // (crate::analysis_runtime::tool_runfiles_tree), so a
                // launcher finds its runfiles next to `$0`.
                if let Some(tree) = crate::analysis_runtime::tool_runfiles_tree(&files_to_run) {
                    if let Some(executable) = files_to_run.executable()
                        && !files.contains(executable)
                    {
                        let artifact = artifact_index.get(executable).ok_or_else(|| {
                            format!(
                                "{}: tool executable has no declared artifact: {}",
                                rule.label, executable.path
                            )
                        })?;
                        artifacts.push(artifact);
                    }
                    tool_trees.push(tree);
                }
                let located = match files_to_run.executable() {
                    Some(executable) => vec![executable.clone()],
                    None => files,
                };
                location_map.add(&label.to_string(), located.iter().cloned());
                if heuristic {
                    label_map.add(&label.to_string(), located.iter().cloned());
                }
                if both_labels {
                    location_map.add(&actual.to_string(), located);
                }
                // RuleContext.getDefaultTemplateVariableProviders
                // (analysis/RuleContext.java:900-940): the `toolchains`
                // prerequisites' TemplateVariableInfo, then the resolved
                // toolchains' (ResolvedToolchainContext.java:56-85).
                if !both_labels
                    && let Some(variables) = custom_providers
                        .get(&dependency)
                        .and_then(|providers| {
                            providers.get(crate::template_variable_info::PROVIDER_ID)
                        })
                        .and_then(|provider| {
                            crate::template_variable_info::variables(provider.value())
                        })
                {
                    template_variables.push(variables);
                }
                for artifact in &artifacts {
                    register_artifact(artifact_index, &artifact.file, artifact);
                }
                tools.extend(artifacts);
            }
        }
        let outputs = rule
            .outs
            .iter()
            .map(|o| {
                rule.label
                    .with_name(o)
                    .map(|label| label.generated_exec_path(&output_root))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if matches!(rule.kind, RuleKind::Genrule) {
            if outputs.is_empty() {
                // GenRuleBase.create (rules/genrule/GenRuleBase.java:75-77) with
                // RuleContext.attributeError's prefix.
                return Err(located(
                    rule.location.as_deref(),
                    format!(
                        "in outs attribute of genrule rule {}: Genrules without outputs don't make sense",
                        crate::rule_declarations::canonical_form(&rule.label)
                    ),
                ));
            }
            if let Some(error) = genrule_executable_error(rule, outputs.len()) {
                return Err(error);
            }
            for (name, path) in rule.outs.iter().zip(&outputs) {
                let output = rule.label.with_name(name)?;
                location_map.add(
                    &output.to_string(),
                    [File::new(FileData {
                        is_directory: false,
                        is_symlink: false,
                        path: path.to_string_lossy().into_owned(),
                        short_path: output.generated_short_path(),
                        owner: rule.label.to_string().into(),
                        is_source: false,
                    })],
                );
            }
            // GenRuleBase.determineCommandTypeAndAttribute
            // (rules/genrule/GenRuleBase.java:262-284): `cmd_bash`, else
            // `cmd` (rule.cmd holds the selected one's value); cmd_bat/cmd_ps
            // are Windows-only.
            let command_attribute = rule
                .native
                .as_deref()
                .and_then(crate::native_rules::NativeTarget::genrule_command)
                .map_or("cmd", |(name, _)| name);
            let base_command = rule.cmd.as_deref().ok_or_else(|| {
                located(
                    rule.location.as_deref(),
                    format!(
                        "in cmd attribute of genrule rule {}: missing value for `cmd` attribute, you can also set `cmd_ps` or `cmd_bat` on Windows and `cmd_bash` on other platforms.",
                        crate::rule_declarations::canonical_form(&rule.label)
                    ),
                )
            })?;
            // The configuration's Make variables (ConfigurationMakeVariableContext);
            // a deferred default target platform is resolved only when
            // `$(TARGET_CPU)` is looked up.
            let platform_key = dependency_key(
                self.configurations
                    .get(config)
                    .native
                    .target_platform()
                    .clone(),
            );
            if order_audit::enabled() {
                order_audit::note_platform_read(
                    &platform_key,
                    matches!(self.platforms.get(&platform_key), Some(Ok(_))),
                );
            }
            let mut surface = self.ctx_surface(
                rule,
                config,
                &output_root,
                match self.platforms.get(&platform_key) {
                    Some(Ok(platform)) => {
                        crate::platforms::TargetPlatform::Resolved(platform.clone())
                    }
                    _ => crate::platforms::TargetPlatform::Deferred,
                },
                template_variables,
            );
            let srcs = inputs
                .iter()
                .map(|a| a.exec.to_path_buf())
                .collect::<Vec<_>>();
            // RuleContext.getPackageDirectory below the output root
            // (GenRuleBase.java:353-355), without a trailing separator.
            let package_directory = rule.label.package_exec_path();
            let rule_dir = if package_directory.as_os_str().is_empty() {
                PathBuf::from(&output_root)
            } else {
                PathBuf::from(&output_root).join(package_directory)
            };
            let repositories = self.repositories.clone();
            let parse =
                |text: &str| repositories.parse(text, &rule.label.repository, &rule.label.package);
            let mut expanded = expand_genrule_command(
                base_command,
                &srcs,
                &outputs,
                &rule_dir,
                &surface,
                &location_map,
                &parse,
            );
            if expanded.as_ref().is_err_and(|error| {
                error
                    .to_string()
                    .contains(crate::platforms::NEEDS_TARGET_PLATFORM)
            }) {
                let platform = self.deferred_target_platform(config, configured)?;
                surface.target_platform = crate::platforms::TargetPlatform::Resolved(platform);
                expanded = expand_genrule_command(
                    base_command,
                    &srcs,
                    &outputs,
                    &rule_dir,
                    &surface,
                    &location_map,
                    &parse,
                );
            }
            // Expander.expand reports an ExpansionException as an attribute
            // error of the command attribute (analysis/Expander.java:159-172);
            // GenRuleBase then stops (RuleContext.hasErrors).
            let command = expanded
                .map_err(|error| format!("{}: {error:#}", rule.label))?
                .map_err(|message| {
                    let label = crate::rule_declarations::canonical_form(&rule.label);
                    crate::rule_errors::located_events(
                        rule.location.as_deref(),
                        [crate::rule_errors::RuleEvents {
                            rule_class: "genrule",
                            label: &label,
                        }
                        .attribute_message(command_attribute, &message)],
                    )
                })?;
            // GenRuleBase.java:130-133 with CommandHelper.expandLabelsHeuristically
            // (:249-256): a failure is an attribute error of `cmd`.
            let command = if heuristic {
                crate::location_expander::expand_labels_heuristically(&command, &parse, &label_map)
                    .map_err(|message| {
                        let label = crate::rule_declarations::canonical_form(&rule.label);
                        crate::rule_errors::located_events(
                            rule.location.as_deref(),
                            [crate::rule_errors::RuleEvents {
                                rule_class: "genrule",
                                label: &label,
                            }
                            .attribute_message("cmd", &message)],
                        )
                    })?
            } else {
                command
            };
            restricted_to_error(rule)?;
            if !self.semantic_only() {
                let producer = OutputProducer::native(&key.label.to_string());
                for output in &outputs {
                    register_output(producers, output, &producer)?;
                }
            }
            // GenRuleBase.java:141-147, 170-175, 212-216: bash sources the
            // `$genrule_setup` script (set -euo pipefail), which is an input;
            // the argv is BashCommandConstructor.asExecArgv (`/bin/bash -c
            // CMD`, no `$0` padding), the environment the configuration's
            // action environment (GenRuleBase.java:210-219, crate::action_env,
            // N42). Commands longer than CommandHelper.maxCommandLength
            // (64000) run from a generated script file in Bazel, which the
            // native profile does not model (N41).
            if command.len() > 64_000 {
                return Err(located(
                    rule.location.as_deref(),
                    format!(
                        "in {command_attribute} attribute of genrule rule {}: the expanded command is {} characters; Bazel runs commands longer than 64000 characters from a generated .genrule_script.sh file, which the native profile does not model",
                        crate::rule_declarations::canonical_form(&rule.label),
                        command.len()
                    ),
                ));
            }
            // The workspace status files a stamping genrule reads.
            let mut stamp_files: Vec<File> = Vec::new();
            if !self.semantic_only() {
                let mut execution_info = rule_execution_info(rule);
                if native_bool(rule, "local") {
                    execution_info.insert("local".to_owned());
                }
                // GenRuleBase.isStampingEnabled (:250-257): stamp = 1, or -1
                // under --stamp (in any configuration, the exec one
                // included); the stable then the volatile workspace status
                // file follow the inputs (:221-224).
                let stamp = match rule
                    .native
                    .as_deref()
                    .and_then(|native| native.attrs.get("stamp"))
                {
                    Some(crate::custom_rule::AttrValue::Int(1)) => true,
                    Some(crate::custom_rule::AttrValue::Int(-1)) => {
                        self.configurations.get(config).native.stamp
                    }
                    _ => false,
                };
                let status_inputs = if stamp {
                    self.ensure_workspace_status(
                        workspace_status,
                        nodes,
                        producers,
                        client_environment,
                        status_client_environment,
                        artifact_index,
                    )?
                    .to_vec()
                } else {
                    Vec::new()
                };
                stamp_files.extend(status_inputs.iter().map(Artifact::file));
                let mut action = Action {
                    id: action_owner.clone(),
                    command: format!(
                        "source {}; {command}",
                        crate::builtin_tools::GENRULE_SETUP_EXEC_PATH
                    ),
                    outputs: outputs.clone(),
                    extra: action::ActionExtra {
                        inherited_environment: action_env.inherited.clone(),
                        // GenRuleAction.MNEMONIC (GenRuleAction.java:35).
                        mnemonic: "Genrule".into(),
                        ..Default::default()
                    },
                    environment: action_env.fixed.clone(),
                    execution_info,
                    embedded_inputs: vec![(
                        crate::builtin_tools::GENRULE_SETUP_EXEC_PATH.into(),
                        crate::builtin_tools::GENRULE_SETUP,
                    )],
                    ..Action::default()
                };
                // The `message` attribute's progress message
                // (GenRuleBase.java:177-186): `MESSAGE LABEL`, else
                // `Executing genrule LABEL`.
                if let Some(message) = rule
                    .native
                    .as_deref()
                    .and_then(|native| native.string("message"))
                    .filter(|message| !message.is_empty())
                {
                    let raw = format!("{message} %{{label}}");
                    action.extra.progress = Some(raw.as_str().into());
                    if crate::aquery::capturing() {
                        action.extra.aquery = Some(std::sync::Arc::new(crate::aquery::Meta {
                            progress: Some(raw),
                            ..Default::default()
                        }));
                    }
                }
                self.set_remote_platform(&mut action, rule, config, None, true);
                let action_inputs = inputs
                    .iter()
                    .cloned()
                    .chain(tools)
                    .chain(status_inputs)
                    .collect::<Vec<_>>();
                // The tools' runfiles trees are shared input groups, as a
                // Starlark action's tools' (GenRuleAction's spawn expands the
                // runfiles tree artifacts CommandHelper resolved).
                self.commit_with(
                    delta::CommitParts {
                        artifact_index,
                        workspace_status: &mut *workspace_status,
                        producers: &mut *producers,
                        nodes: &mut *nodes,
                        source_inputs: &mut *source_inputs,
                        listed_tree_actions: &mut *listed_tree_actions,
                        client_environment,
                        status_client_environment,
                        input_groups,
                        input_memos,
                    },
                    |builder| {
                        builder.commit_action(
                            action,
                            action_inputs,
                            &tool_trees,
                            None,
                            &key.label.to_string(),
                            &main_ignored,
                            None,
                        )
                    },
                )?;
            }
            let artifacts = outputs
                .into_iter()
                .enumerate()
                .map(|(index, exec)| {
                    Artifact::new(
                        exec.clone(),
                        exec,
                        Some((action_owner.clone(), index)),
                        rule.label.to_string(),
                        false,
                        false,
                    )
                })
                .collect::<Vec<_>>();
            for artifact in &artifacts {
                register_artifact(artifact_index, &artifact.file, artifact);
                declared.insert(config, artifact.exec.to_path_buf(), artifact.clone());
            }
            if retain_actions {
                let view_owner = crate::target_actions::ViewOwner {
                    label: &rule.label,
                    tool: self.configurations.get(config).native.is_exec,
                };
                // Its repr: GenRuleBase.java:177-186's progress message.
                let view_repr = view_owner.pretty(&match rule
                    .native
                    .as_deref()
                    .and_then(|native| native.string("message"))
                    .filter(|message| !message.is_empty())
                {
                    Some(message) => format!("{message} %{{label}}"),
                    None => "Executing genrule %{label}".to_owned(),
                });
                // GenRuleBase.java:168-232: the GenRuleAction's view, its
                // inputs the `srcs`, the tools, `$genrule_setup` and the
                // workspace status files, in that order.
                let setup_path = crate::builtin_tools::GENRULE_SETUP_EXEC_PATH;
                let setup = File::new(FileData {
                    is_directory: false,
                    is_symlink: false,
                    path: setup_path.to_owned(),
                    short_path: setup_path
                        .strip_prefix("external/")
                        .map_or_else(|| setup_path.to_owned(), |rest| format!("../{rest}")),
                    owner: "@@bazel_tools//tools/genrule:genrule-setup.sh"
                        .to_owned()
                        .into(),
                    is_source: true,
                });
                let view = crate::target_actions::ActionView::native(
                    "Genrule",
                    view_repr,
                    Some(vec![
                        "/bin/bash".to_owned(),
                        "-c".to_owned(),
                        format!("source {setup_path}; {command}"),
                    ]),
                    inputs
                        .iter()
                        .map(Artifact::file)
                        .chain(tool_files)
                        .chain(std::iter::once(setup))
                        .chain(stamp_files)
                        .collect(),
                    artifacts.iter().map(Artifact::file).collect(),
                    action_env
                        .fixed
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect(),
                );
                custom_providers.entry(key.clone()).or_default().insert(
                    crate::target_actions::PROVIDER_ID.to_owned(),
                    crate::target_actions::TargetActions::with_native(
                        &[],
                        view_owner,
                        vec![view],
                        Some(self.repositories.clone()),
                    )
                    .frozen(),
                );
            }
            runfiles_info.insert(
                key.clone(),
                Arc::new(
                    crate::runfiles::TargetRunfiles::genrule(
                        &artifacts.iter().map(Artifact::file).collect::<Vec<_>>(),
                        genrule_is_executable(rule),
                    )
                    .map_err(|error| format!("{}: {error:#}", rule.label))?,
                ),
            );
            dry.insert(key, Arc::new(artifacts));
        } else if let Some(doc_extract) = doc_extract {
            // StarlarkDocExtract.createBinaryProtoOutput (BinaryFileWriteAction)
            // and createTextProtoOutput (FileWriteAction): the binary proto is
            // the files to build, the text proto an implicit output.
            let mut artifacts = Vec::new();
            for (index, (suffix, content)) in [
                ("binaryproto", doc_extract.binary),
                ("textproto", doc_extract.text),
            ]
            .into_iter()
            .enumerate()
            {
                let output = rule
                    .label
                    .with_name(&format!("{}.{suffix}", rule.label.name))?
                    .generated_exec_path(&output_root);
                let id = format!("{action_owner}#{index}");
                if !self.semantic_only() {
                    let producer = OutputProducer::native(&key.label.to_string());
                    register_output(producers, &output, &producer)?;
                    let action = Action {
                        id: id.clone(),
                        outputs: vec![output.clone()],
                        write: Some(action::WriteAction {
                            content: content.into(),
                            executable: false,
                        }),
                        extra: action::ActionExtra {
                            mnemonic: "FileWrite".into(),
                            ..Default::default()
                        },
                        ..Action::default()
                    };
                    self.commit_with(
                        delta::CommitParts {
                            artifact_index,
                            workspace_status: &mut *workspace_status,
                            producers: &mut *producers,
                            nodes: &mut *nodes,
                            source_inputs: &mut *source_inputs,
                            listed_tree_actions: &mut *listed_tree_actions,
                            client_environment,
                            status_client_environment,
                            input_groups,
                            input_memos,
                        },
                        |builder| {
                            builder.commit_action(
                                action,
                                Vec::new(),
                                &[],
                                None,
                                &key.label.to_string(),
                                &main_ignored,
                                None,
                            )
                        },
                    )?;
                }
                let artifact = Artifact::new(
                    output.clone(),
                    output,
                    Some((id, 0)),
                    rule.label.to_string(),
                    false,
                    false,
                );
                register_artifact(artifact_index, &artifact.file, &artifact);
                declared.insert(config, artifact.exec.to_path_buf(), artifact.clone());
                artifacts.push(artifact);
            }
            artifacts.truncate(1);
            runfiles_info.insert(
                key.clone(),
                Arc::new(
                    crate::runfiles::TargetRunfiles::genrule(&[artifacts[0].file()], false)
                        .map_err(|error| format!("{}: {error:#}", rule.label))?,
                ),
            );
            dry.insert(key, Arc::new(artifacts));
        } else if let Some(genquery) = genquery {
            // QueryResultAction: the rule's one output, named like the rule.
            let output = rule.label.generated_exec_path(&output_root);
            if !self.semantic_only() {
                let producer = OutputProducer::native(&key.label.to_string());
                register_output(producers, &output, &producer)?;
                let action = Action {
                    id: action_owner.clone(),
                    outputs: vec![output.clone()],
                    write: Some(action::WriteAction {
                        content: genquery.content.into(),
                        executable: false,
                    }),
                    extra: action::ActionExtra {
                        // QueryResultAction is an AbstractFileWriteAction.
                        mnemonic: "FileWrite".into(),
                        ..Default::default()
                    },
                    ..Action::default()
                };
                self.commit_with(
                    delta::CommitParts {
                        artifact_index,
                        workspace_status: &mut *workspace_status,
                        producers: &mut *producers,
                        nodes: &mut *nodes,
                        source_inputs: &mut *source_inputs,
                        listed_tree_actions: &mut *listed_tree_actions,
                        client_environment,
                        status_client_environment,
                        input_groups,
                        input_memos,
                    },
                    |builder| {
                        builder.commit_action(
                            action,
                            Vec::new(),
                            &[],
                            None,
                            &key.label.to_string(),
                            &main_ignored,
                            None,
                        )
                    },
                )?;
            }
            let artifact = Artifact::new(
                output.clone(),
                output,
                Some((action_owner.clone(), 0)),
                rule.label.to_string(),
                false,
                false,
            );
            register_artifact(artifact_index, &artifact.file, &artifact);
            declared.insert(config, artifact.exec.to_path_buf(), artifact.clone());
            runfiles_info.insert(
                key.clone(),
                Arc::new(
                    crate::runfiles::TargetRunfiles::genrule(&[artifact.file()], false)
                        .map_err(|error| format!("{}: {error:#}", rule.label))?,
                ),
            );
            dry.insert(key, Arc::new(vec![artifact]));
        } else if native_results::plain(rule) {
            // T2: the results a worker computes too (native_results).
            let mut registered = Vec::new();
            let plain = {
                let reads = MapReads {
                    dry: Some(&*dry),
                    custom_providers: Some(&*custom_providers),
                    runfiles_info: Some(&*runfiles_info),
                    declared: Some(&*declared),
                    ..MapReads::default()
                };
                Self::native_plain_in(
                    self,
                    &reads,
                    configured,
                    rule,
                    &key,
                    config,
                    inputs,
                    &mut |artifact| registered.push(artifact.clone()),
                )
            };
            for artifact in &registered {
                register_artifact(artifact_index, &artifact.file, artifact);
            }
            let plain = plain?;
            if let Some(providers) = plain.providers {
                custom_providers.insert(key.clone(), providers);
            }
            if let Some(runfiles) = plain.runfiles_info {
                runfiles_info.insert(key.clone(), runfiles);
            }
            dry.insert(key, Arc::new(plain.dry));
        } else {
            restricted_to_error(rule)?;
            // The native platform providers, visible to Starlark as
            // dep[platform_common.X] (crate::platform_providers).
            if let Some(node) = configured.get(&key)
                && !forwards(rule)
            {
                use crate::platform_providers::Provider;
                let provider = match (
                    &node.constraint_setting,
                    &node.constraint_value,
                    &node.platform,
                ) {
                    (Some(info), _, _) => {
                        Some(Provider::Setting(ConstraintSettingInfo::clone(info)))
                    }
                    (_, Some(info), _) => Some(Provider::Value(ConstraintValueInfo::clone(info))),
                    (_, _, Some(info)) => Some(Provider::Platform(info.clone())),
                    _ => None,
                };
                if let Some(provider) = provider {
                    let (id, value) = crate::platform_providers::freeze(provider)?;
                    custom_providers.insert(key.clone(), BTreeMap::from([(id, value)]));
                }
                // ConfigFeatureFlagProvider, visible as
                // dep[config_common.FeatureFlagInfo].
                if let Some(flag) = &node.feature_flag {
                    let value = crate::feature_flags::freeze(
                        crate::feature_flags::FeatureFlagValue::clone(flag),
                    )?;
                    custom_providers.insert(
                        key.clone(),
                        BTreeMap::from([(crate::feature_flags::PROVIDER_ID.to_owned(), value)]),
                    );
                }
            }
            // An alias-like target forwards its actual's files (above) and
            // providers.
            if matches!(rule.kind, RuleKind::Native("java_plugins_flag_alias")) {
                let mut plugins = Vec::new();
                for edge in self.rule_edges(rule, config) {
                    if edge.attribute != ":java_plugins" {
                        continue;
                    }
                    let label = self.resolve_rule_src(rule, &edge.label)?;
                    let view = self.plan_dependency_view(
                        configured,
                        dry,
                        custom_providers,
                        provider_keys,
                        runfiles_info,
                        artifact_index,
                        declared,
                        native_output_groups,
                        validation,
                        target_identities,
                        views,
                        &label,
                        exec_config,
                    )?;
                    let providers = &view.providers;
                    if view.is_rule
                        && !crate::java_plugins::PROVIDER_IDS
                            .iter()
                            .any(|id| providers.contains_key(*id))
                    {
                        return Err(located(
                            rule.location.as_deref(),
                            format!(
                                "in :java_plugins attribute of java_plugins_flag_alias rule {}: '{}' does not have mandatory providers: 'JavaPluginInfo' or 'JavaPluginInfo'",
                                crate::rule_declarations::canonical_form(&rule.label),
                                view.label,
                            ),
                        ));
                    }
                    plugins.push(providers.clone());
                }
                let providers = crate::java_plugins::merge(&plugins).map_err(|error| {
                    located(rule.location.as_deref(), format!("{}: {error}", rule.label))
                })?;
                custom_providers.insert(key.clone(), providers);
                // RuleConfiguredTargetBuilder's default files and the explicit
                // RunfilesProvider.EMPTY: do not forward plugin artifacts.
                inputs.clear();
            }
            if forwards(rule) {
                let actual = dependency_key(self.resolve_rule_src(rule, &rule.srcs[0])?);
                if let Some(providers) = custom_providers.get(&actual).cloned() {
                    custom_providers.insert(key.clone(), providers);
                }
                if let Some(runfiles) = runfiles_info.get(&actual).cloned() {
                    runfiles_info.insert(key.clone(), runfiles);
                }
            }
            if let (RuleKind::Filegroup, Some(native)) = (&rule.kind, &rule.native) {
                // Filegroup.create (rules/filegroup/Filegroup.java:52-62): an
                // output group named with OutputGroupInfo.INTERNAL_SUFFIX is
                // an attribute error; a non-empty one replaces the `srcs`
                // files as the files to build (and the single-file
                // executable, the data runfiles' first part):
                // getArtifactsForOutputGroup (:133-146) adds each `srcs`
                // prerequisite's group — OutputGroupInfo.get(dep), the
                // provider its dependents see (a source file has none, an
                // output file only its generating rule's `_validation`
                // group, a native rule its framework groups, an alias its
                // actual's) — to one stable-order set.
                let output_group = native.string("output_group").unwrap_or_default();
                if output_group.ends_with(crate::output_group_info::INTERNAL_SUFFIX) {
                    let label = crate::rule_declarations::canonical_form(&rule.label);
                    return Err(crate::rule_errors::located_events(
                        rule.location.as_deref(),
                        [crate::rule_errors::RuleEvents {
                            rule_class: "filegroup",
                            label: &label,
                        }
                        .attribute_message(
                            "output_group",
                            &format!(
                                "Output group {output_group} is not permitted for reference in filegroups."
                            ),
                        )],
                    ));
                }
                if !output_group.is_empty() {
                    let mut selected_views = Vec::new();
                    for text in &rule.srcs {
                        let label = self.resolve_rule_src(rule, text)?;
                        let view = self.plan_dependency_view(
                            configured,
                            dry,
                            custom_providers,
                            provider_keys,
                            runfiles_info,
                            artifact_index,
                            declared,
                            native_output_groups,
                            validation,
                            target_identities,
                            views,
                            &label,
                            config,
                        )?;
                        selected_views.push(view);
                    }
                    let files = native_results::output_group_files(&selected_views, output_group);
                    let mut selected = Vec::with_capacity(files.len());
                    for file in &files {
                        let artifact = self
                            .indexed_artifact(
                                file,
                                artifact_index,
                                workspace_status,
                                nodes,
                                producers,
                                client_environment,
                                status_client_environment,
                            )?
                            .ok_or_else(|| {
                                format!(
                                    "{}: output group '{output_group}' file has no declared artifact identity: {}",
                                    rule.label, file.path
                                )
                            })?;
                        selected.push(artifact);
                    }
                    inputs = selected;
                }
                // Each `srcs` and `data` prerequisite's files to build and
                // runfiles providers (Filegroup.java:80-104). A `data`
                // prerequisite's source files join the artifact index like
                // the `srcs` inputs above (they are runfiles).
                let mut prerequisites = |labels: &[&str]| -> Result<Vec<_>, String> {
                    let mut found = Vec::new();
                    for text in labels {
                        let label = self.resolve_rule_src(rule, text)?;
                        let artifacts = self.artifacts(&label, config, dry, declared)?;
                        for artifact in artifacts.iter() {
                            register_artifact(artifact_index, &artifact.file, artifact);
                        }
                        let files = artifacts.iter().map(Artifact::file).collect::<Vec<_>>();
                        let actual = self
                            .forwarded_actual(configured, &dependency_key(label.clone()))
                            .unwrap_or_else(|| label.clone());
                        let target = self.target(&actual)?;
                        let runfiles = dependency_runfiles(
                            &target,
                            &files,
                            runfiles_info.get(&dependency_key(actual)),
                        );
                        found.push((files, runfiles));
                    }
                    Ok(found)
                };
                let srcs = prerequisites(
                    &rule
                        .srcs
                        .iter()
                        .map(|label| label.as_str())
                        .collect::<Vec<_>>(),
                )?;
                let data = prerequisites(
                    &native
                        .labels("data")
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                )?;
                let files = inputs.iter().map(Artifact::file).collect::<Vec<_>>();
                fn pairs(
                    prerequisites: &[(Vec<File>, Arc<crate::runfiles::TargetRunfiles>)],
                ) -> Vec<(&[File], &crate::runfiles::TargetRunfiles)> {
                    prerequisites
                        .iter()
                        .map(|(files, runfiles)| (files.as_slice(), &**runfiles))
                        .collect()
                }
                runfiles_info.insert(
                    key.clone(),
                    Arc::new(
                        crate::runfiles::TargetRunfiles::filegroup(
                            &files,
                            &pairs(&srcs),
                            &pairs(&data),
                        )
                        .map_err(|error| format!("{}: {error:#}", rule.label))?,
                    ),
                );
            }
            if let (RuleKind::Native("test_suite"), Some(native)) = (&rule.kind, &rule.native) {
                // TestSuite.create (rules/test/TestSuite.java:51-90): no files
                // to build; the data runfiles of `tests` and `$implicit_tests`
                // whose test rules (TestTagsProvider: Rule.getRuleTags,
                // through an alias too) match the suite's tags without
                // `manual`; suites are never filtered.
                use crate::test_command::{matches_filters, sort_tags_by_sense};
                let (required, excluded) = sort_tags_by_sense(&native.tags);
                let mut labels = native.labels("tests");
                labels.extend(self.implicit_tests(rule).iter().map(ToString::to_string));
                let mut members = Vec::new();
                for text in labels {
                    let label = self.resolve_rule_src(rule, &text)?;
                    let actual = self
                        .forwarded_actual(configured, &dependency_key(label.clone()))
                        .unwrap_or_else(|| label.clone());
                    let target = self.target(&actual)?;
                    if let Target::Rule(member) = &target
                        && let Some(tags) = rule_tags_of(member)
                        && !matches_filters(&tags, &required, &excluded, true)
                    {
                        continue;
                    }
                    let files = self
                        .artifacts(&label, config, dry, declared)?
                        .iter()
                        .map(Artifact::file)
                        .collect::<Vec<_>>();
                    let runfiles = dependency_runfiles(
                        &target,
                        &files,
                        runfiles_info.get(&dependency_key(actual)),
                    );
                    members.push((files, runfiles));
                }
                let members = members
                    .iter()
                    .map(|(files, runfiles)| (files.as_slice(), &**runfiles))
                    .collect::<Vec<_>>();
                runfiles_info.insert(
                    key.clone(),
                    Arc::new(
                        crate::runfiles::TargetRunfiles::test_suite(&members)
                            .map_err(|error| format!("{}: {error:#}", rule.label))?,
                    ),
                );
            }
            dry.insert(key, Arc::new(inputs));
        }
        Ok(())
    }

    /// AliasConfiguredTarget: the end of the alias chain of an alias-like
    /// planned target (dependents see its label, kind and providers).
    fn forwarded_actual(
        &self,
        configured: &ConfiguredNodes,
        key: &ConfiguredTargetKey,
    ) -> Option<Label> {
        configured.get(key)?.actual.as_ref()?;
        Some(self.alias_chain(configured, key.config, &key.label).1)
    }

    /// Requested keys delegating to the key a rule transition analyzed them
    /// under see that key's files and providers, copied once the delegate is
    /// planned (dependents follow it in analysis order). Delegations recorded
    /// since the last call (also between early flushes, Self::plan_pending)
    /// join the pending ones first.
    fn flush_delegations(&self, state: &mut ActionPlanning) {
        flush_recorded_delegations(&self.rule_delegations, state);
    }

    /// Phase 2 of every planned target not planned yet, in plan order.
    fn plan_targets(
        &mut self,
        state: &mut ActionPlanning,
        plan: &mut Plan,
        configured: &mut ConfiguredNodes,
        // M5 span ownership, see plan_targets_timed callers.
        outer: bool,
    ) -> Result<(), String> {
        // M5 (docs/PARALLEL_ANALYSIS.md "P3 instrumentation"): per-stage
        // timers; inert unless BAZEL_RS_TIMING=1. `outer` marks the
        // phase-2 call in plan_build (span end) vs plan_pending flushes
        // driven inside phase 1, whose targets time identically; the
        // span starts at the first plan_targets entry either way.
        crate::plan_timings::note_span_start();
        let before = state.done;
        // The plan lives in `self` while phase 2 walks it: a target's phase
        // 2 may analyze (and so plan) more targets (Self::planning_plan).
        let outer_plan = self.planning_plan.replace(std::mem::take(plan));
        let result = self.plan_targets_walk(state, configured);
        *plan = std::mem::replace(&mut self.planning_plan, outer_plan).unwrap_or_default();
        crate::plan_timings::record_batch(outer, state.done.saturating_sub(before) as u64);
        if outer {
            crate::plan_timings::record_span();
        }
        result
    }

    fn plan_targets_timed(
        &mut self,
        state: &mut ActionPlanning,
        configured: &mut ConfiguredNodes,
    ) -> Result<(), String> {
        while let Some((key, rule)) = self
            .planning_plan
            .as_ref()
            .and_then(|plan| plan.get(state.done))
            .cloned()
        {
            let (key, rule) = (&key, &rule);
            // S3 pass 2: what the tape applied before this turn.
            self.eval_pass2_turn(state.done);
            self.eval_pass2_track(state.done);
            let index = state.done as u64;
            state.done += 1;
            crate::progress::analysis_configured(state.done);
            // --profile: this entry's `configured target` span.
            let span = crate::profile::TargetSpan::start(&key.label, rule.rule_class_name());
            self.flush_delegations(state);
            state.delegated_keys.clear();
            if !self.keep_going {
                self.plan_one_target(state, key, rule, configured, index)
                    .inspect_err(|error| {
                        // B123: the failing target is the root cause.
                        crate::bep::note_rule_failure(&key.label, key.config.to_string(), error);
                    })?;
                continue;
            }
            // --keep_going (docs/KEEP_GOING.md): a target above a failure is
            // skipped before its implementation could read the failed
            // dependency's (missing) providers; a target's own failure is
            // a root cause, reported once, and fails what is above it.
            if self.keep_going_state.dependency_failed(key) {
                self.keep_going_state.fail_propagated(key);
                span.skip();
                continue;
            }
            match self.plan_one_target(state, key, rule, configured, index) {
                Ok(()) => self.keep_going_state.planned(key),
                Err(error) => self.keep_going_state.fail_own(key, error),
            }
        }
        self.flush_delegations(state);
        Ok(())
    }

    /// Phase 2 of one plan entry: prepare, compute, commit.
    fn plan_one_target(
        &mut self,
        state: &mut ActionPlanning,
        key: &ConfiguredTargetKey,
        rule: &Arc<Rule>,
        configured: &mut ConfiguredNodes,
        index: u64,
    ) -> Result<(), String> {
        let depth = self.track_depth();
        self.track_planning(key);
        let started = self.tracking().then(std::time::Instant::now);
        let result = self.plan_one_target_body(state, key, rule, configured, index);
        if let Some(started) = started {
            self.track_cost(started.elapsed());
        }
        self.track_restore(depth);
        result
    }

    /// [`Self::plan_one_target_inner`] with a rule error's
    /// ConfiguredValueCreationException event (B106, [`configured_failure`]).
    fn plan_one_target_body(
        &mut self,
        state: &mut ActionPlanning,
        key: &ConfiguredTargetKey,
        rule: &Arc<Rule>,
        configured: &mut ConfiguredNodes,
        index: u64,
    ) -> Result<(), String> {
        self.plan_one_target_inner(state, key, rule, configured, index)
            .map_err(|error| configured_failure(error, rule, key.config))
    }

    fn plan_one_target_inner(
        &mut self,
        state: &mut ActionPlanning,
        key: &ConfiguredTargetKey,
        rule: &Arc<Rule>,
        configured: &mut ConfiguredNodes,
        index: u64,
    ) -> Result<(), String> {
        use crate::plan_timings::{PlanStage, StageTimer};
        if configured
            .get(key)
            .is_some_and(|node| node.incompatible.is_some())
        {
            // Includes plan_pending's early flushes. No prepare, implementation,
            // normal provider synthesis, action lowering or runfiles rendering.
            state.dry.insert(key.clone(), Arc::new(Vec::new()));
            state
                .runfiles_info
                .insert(key.clone(), Arc::new(Default::default()));
            return Ok(());
        }
        {
            // The P1 split of plan_target (review §3): prepare builds the
            // coordinator context and the owned snapshot, compute runs the
            // pure implementation analysis, commit applies the effects in
            // the sequential order. Phase 1 remains fully sequential.
            let class = crate::plan_timings::class_id(rule.rule_class_name());
            let timer = StageTimer::start(PlanStage::Prepare, index, class);
            let prepared = self.prepare_target(state, key, rule, configured)?;
            timer.finish();
            let PreparedTarget {
                key,
                config,
                output_root,
                action_env,
                action_owner,
                exec_config,
                main_ignored,
                transitive,
                kind,
            } = prepared;
            let mut computed = None;
            let kind = match kind {
                PreparedKind::Custom(custom) => {
                    let mut custom = *custom;
                    let timer = StageTimer::start(PlanStage::Compute, index, class);
                    let (snapshot, outcome) = Engine::compute_target(custom.snapshot);
                    timer.finish();
                    custom.snapshot = snapshot;
                    computed = Some(outcome);
                    PreparedKind::Custom(Box::new(custom))
                }
                other => other,
            };
            let prepared = PreparedTarget {
                key,
                config,
                output_root,
                action_env,
                action_owner,
                exec_config,
                main_ignored,
                transitive,
                kind,
            };
            let timer = StageTimer::start(PlanStage::Commit, index, class);
            let verified_key = parallel::verifying_ahead().then(|| prepared.key.clone());
            let committed = parallel::verify_no_outputs(verified_key.as_ref(), rule, || {
                self.commit_target(state, configured, rule, prepared, computed)
            });
            timer.finish();
            committed?;
        }
        Ok(())
    }

    /// Plans the targets analyzed so far (all complete, in post-order) before
    /// the rest of phase 1 continues, so that a `config_setting` sees the
    /// providers its Starlark `flag_values` keys return (FeatureFlagInfo,
    /// ConfigSetting.java:651-687): in Bazel the key's implementation runs
    /// before the config_setting's (a Skyframe dependency).
    ///
    /// The planning state is absent while action planning itself runs (an
    /// implementation's analysis reaching a `config_setting` with Starlark
    /// keys, e.g. a deferred target platform's tree): a nested flush is not
    /// modelled and fails explicitly.
    fn plan_pending(
        &mut self,
        config_setting: &Rule,
        flags: &[ConfiguredTargetKey],
        plan: &mut Plan,
        configured: &mut ConfiguredNodes,
    ) -> Result<(), String> {
        if let Some(error) = self.eval_flush_failure.take() {
            return Err(error);
        }
        let Some(mut state) = self.action_planning.take() else {
            return Err(format!(
                "config_setting {}: the implementation of a Starlark flag_values key is needed during action planning (a nested flush of pending targets); this is not implemented in the native profile",
                crate::rule_declarations::canonical_form(&config_setting.label)
            ));
        };
        let timer = crate::plan_timings::StageTimer::start(
            crate::plan_timings::PlanStage::PendingFlush,
            u64::MAX,
            0,
        );
        let result = self.plan_targets(&mut state, plan, configured, false);
        timer.finish();
        self.action_planning = Some(state);
        result?;
        // --keep_going: the config_setting fails when one of its own
        // Starlark flag keys failed (now or in an earlier flush), with the
        // flag's root cause (ConfigSetting depends on the flag's
        // ConfiguredTargetValue; genuine Bazel 9.3.1, docs/KEEP_GOING.md):
        // another target's failure in the flush fails only what is above
        // it.
        if self.keep_going {
            for flag in flags {
                if let Some(error) = self.keep_going_state.failure_of(flag) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// The FeatureFlagInfo a planned Starlark target returned.
    fn planned_feature_flag(
        &self,
        key: &ConfiguredTargetKey,
    ) -> Option<crate::feature_flags::FeatureFlagValue> {
        let providers = self.action_planning.as_ref()?.custom_providers.get(key)?;
        crate::feature_flags::value_of(providers.get(crate::feature_flags::PROVIDER_ID)?.value())
    }

    /// Phase 1 of `plan_build`: the requested targets, then the top-level
    /// aspects' own attribute dependencies, analyzed in order.
    fn analyze_requested(
        &mut self,
        labels: &[Label],
        top: ConfigId,
        configured: &mut ConfiguredNodes,
        plan: &mut Plan,
        mut checkpoint: Option<&mut root_checkpoint::Callback<'_>>,
    ) -> Result<root_checkpoint::Outcome, String> {
        for (position, label) in labels.iter().enumerate() {
            // A requested non-alias rule is first keyed in the untrimmed
            // top-level configuration, then in its test-trimmed one
            // (TestTrimmingTransitionFactory.create,
            // analysis/test/TestTrimmingTransitionFactory.java:92-135:
            // aliases may point to tests and are not trimmed).
            self.requested_trimmed_root = match self.target(label) {
                Ok(Target::Rule(rule))
                    if !forwards(&rule) && !matches!(rule.kind, RuleKind::PackageGroup(_)) =>
                {
                    Some(ConfiguredTargetKey::new(rule.label.clone(), top))
                }
                _ => None,
            };
            let mut active = Vec::new();
            if self.keep_going {
                self.keep_going_state.current = Some(label.clone());
            }
            self.track_root_entry(position, plan.len());
            self.root_plan_offsets.push(plan.len());
            self.track_root_analysis(Some(position));
            let analyzed = self.analyze(label, top, &mut active, configured, plan);
            self.track_root_analysis(None);
            let analyzed =
                analyzed.and_then(|()| self.check_requested_compatibility(configured, label, top));
            self.requested_trimmed_root = None;
            self.keep_going_state.current = None;
            let analyzed = analyzed.map_err(|error| match error.split_once(ANALYSIS_ABORTED) {
                // BuildView: `Analysis of target 'L' failed; build
                // aborted: MESSAGE` for the requested target.
                Some((_, message)) => format!(
                    "Analysis of target '{}' failed; build aborted: {message}",
                    crate::rule_declarations::canonical_form(label)
                ),
                None => error,
            });
            match analyzed {
                // --keep_going: the target is skipped (docs/KEEP_GOING.md).
                // A failure is the target's own unless the active chain it
                // left reaches below the target's own key (a dependency's
                // analysis failed: `Analysis failed`).
                Err(error) if self.keep_going => {
                    let dependency =
                        keep_going::dependency_failure(&error, label, active.len() > 1);
                    self.keep_going_state
                        .fail_target(label.clone(), dependency, error);
                }
                analyzed => {
                    if analyzed.is_err() {
                        self.analysis_failed_root = Some(label.clone());
                    }
                    analyzed?;
                    if let Some(callback) = checkpoint.as_deref_mut()
                        && let root_checkpoint::Outcome::AcceptedQuery(graph) = self.root_cut(
                            position,
                            configured.len().saturating_add(plan.len()),
                            callback,
                        )?
                    {
                        return Ok(root_checkpoint::Outcome::AcceptedQuery(graph));
                    }
                }
            }
        }
        self.track_root_entry(labels.len(), plan.len());
        self.analyze_top_level_aspects(labels, top, configured, plan)?;
        Ok(root_checkpoint::Outcome::Continue(()))
    }

    /// The end of phase 1 (`analyze_requested`, also after the evaluator's
    /// requested targets: eval-coverage): the top-level aspects' own
    /// attribute dependencies, analyzed by the walk in order.
    fn analyze_top_level_aspects(
        &mut self,
        labels: &[Label],
        top: ConfigId,
        configured: &mut ConfiguredNodes,
        plan: &mut Plan,
    ) -> Result<(), String> {
        // After the evaluator, cquery's capture holds what the tape replayed
        // (its symbols mapped); the walk writes the aspects' part with the
        // capture's own ids, in the walk's order (cquery --aspects).
        debug_assert!(
            self.cquery_capture
                .as_ref()
                .is_none_or(|capture| capture.replay_error().is_none()),
            "the evaluator's cquery capture replay failed before the top-level aspects"
        );
        // N58: the top-level aspects' applications on each requested target
        // and along their `attr_aspects` closure are analyzed like any
        // dependency (ToplevelStarlarkAspectFunction over AspectFunction:
        // the AspectValue depends on the aspect's own attributes, each in
        // its attribute's configuration, Self::aspect_attribute_configurations),
        // their attribute dependencies validated from the aspect's `.bzl`
        // package.
        let aspects = self.top_level_aspects_list()?;
        if aspects.is_empty() {
            return Ok(());
        }
        let mut seen = BTreeSet::new();
        for label in labels {
            if self.keep_going_state.failed_targets.contains_key(label) {
                continue;
            }
            if !matches!(self.target(label)?, Target::Rule(_) | Target::Output(..)) {
                continue;
            }
            let analyzed = self.analyze_aspect_applications(
                label,
                top,
                aspects.clone(),
                &mut Vec::new(),
                configured,
                plan,
                &mut seen,
            );
            match analyzed {
                Err(error) if self.keep_going => {
                    self.keep_going_state
                        .fail_target(label.clone(), true, error);
                }
                analyzed => {
                    analyzed?;
                }
            }
        }
        Ok(())
    }

    /// Start phase-1 package prefetch (crate::prefetch) for a build's
    /// analysis: with more than one loading thread, outside the replay of
    /// local repository rules (a pinned repository set), once the module
    /// graph is resolved (workers never resolve it). The packages loaded so
    /// far (the target patterns') settle it and seed its queue.
    ///
    /// Also while the analysis snapshot records (W6R): what a worker
    /// observes reaches the recording with its unit's commit, a memo hit
    /// or a counting root (crate::observed_fs frames), so a recording is
    /// the threads-1 one; `BAZEL_RS_SNAPSHOT_PREFETCH=0` keeps prefetch off
    /// while recording (diagnostics; not part of the snapshot key).
    fn start_prefetch(&mut self, labels: &[Label]) {
        self.stop_prefetch();
        if self.loading_phase_threads <= 1
            || !self.repositories.prefetch_allowed()
            // The inline-fallback test hook loads every package itself.
            || std::env::var_os("BAZEL_RS_LOADING_NO_DEMAND").is_some()
            || std::env::var_os("BAZEL_RS_DEBUG_NO_PREFETCH").is_some()
            || (crate::observed_fs::recording()
                && std::env::var_os("BAZEL_RS_SNAPSHOT_PREFETCH").is_some_and(|value| value == "0"))
        {
            return;
        }
        // The repository store's path is computed on the coordinator (its
        // first computation is recorded, W6R); it is with the module graph.
        let _ = self.repositories.source_cache_path();
        let Some(prefetch) = crate::prefetch::Prefetcher::start(
            self.repositories.clone(),
            self.loading_phase_threads,
            self.packages
                .iter()
                .map(|(id, package)| (id.clone(), package.rules.clone())),
            loading_jitter_millis(),
        ) else {
            return;
        };
        // The requested targets' own dependencies come first.
        for label in labels {
            let Some(package) = self.packages.get(&label.package_id()) else {
                continue;
            };
            let rule = match package.get(label) {
                Some(rule) => Some(rule),
                None => self.generated.get(label).and_then(|(owner, _)| {
                    self.packages
                        .get(&owner.package_id())
                        .and_then(|package| package.get(owner))
                }),
            };
            if let Some(rule) = rule {
                prefetch.submit_rule(rule);
            }
        }
        self.prefetch = Some(prefetch);
        self.prefetch_followed.clear();
    }

    /// Stop phase-1 prefetch: workers finish their current unit; units
    /// nobody demanded are dropped unreported.
    fn stop_prefetch(&mut self) {
        if let Some(prefetch) = self.prefetch.take() {
            prefetch.shutdown();
        }
        self.prefetch_followed = HashSet::new();
        self.prefetch_platforms = None;
    }

    /// Phase-1 prefetch: the first analysis of `rule` queues the targets
    /// it names (what analysis demands next).
    fn prefetch_rule(&mut self, rule: &Rule) {
        if let Some(prefetch) = &self.prefetch
            && !self.prefetch_followed.contains(&rule.label)
        {
            self.prefetch_followed.insert(rule.label.clone());
            prefetch.submit_rule(rule);
        }
    }

    /// Query loading (crate::engine::query): the package prefetch of a
    /// `query` command's transitive visitations — the build's phase-1
    /// prefetcher (same workers, same commit at the sequential demand
    /// point, so output is the threads-1 one), seeded as the query
    /// discovers targets ([`Self::prefetch_query_label`]).
    /// `all_branches`: the visitation follows every select() branch
    /// (crate::prefetch::Prefetcher::visit_all_branches).
    pub(crate) fn start_query_prefetch(&mut self, all_branches: bool) {
        if self.prefetch.is_none() {
            self.start_prefetch(&[]);
        }
        if all_branches && let Some(prefetch) = &self.prefetch {
            prefetch.visit_all_branches();
        }
    }

    pub(crate) fn stop_query_prefetch(&mut self) {
        self.stop_prefetch();
    }

    /// Query prefetch: the targets the loaded rule `label` names are queued
    /// (once per rule). Not a rule, or not loaded: nothing.
    pub(crate) fn prefetch_query_label(&mut self, label: &Label) {
        let Some(prefetch) = &self.prefetch else {
            return;
        };
        if self.prefetch_followed.contains(label) {
            return;
        }
        let Some(rule) = self
            .packages
            .get(&label.package_id())
            .and_then(|package| package.rules.get(label))
        else {
            return;
        };
        self.prefetch_followed.insert(label.clone());
        prefetch.submit_rule(rule);
    }

    /// The requested targets that print a build result and the artifacts
    /// they display (BuildResultPrinter.filterTargetsToPrint and
    /// getArtifactsToPrint): no source file target (shouldConsiderForDisplay),
    /// no output file whose generating rule is requested too and builds it
    /// (it shows under its rule), and only generated artifacts
    /// (shouldDisplay), each once.
    fn displayed_results(
        &mut self,
        results: Vec<(Label, Vec<Artifact>)>,
    ) -> Result<Vec<(Label, Vec<Artifact>)>, String> {
        let requested: HashMap<Label, HashSet<SharedPath>> = results
            .iter()
            .map(|(label, artifacts)| {
                (
                    label.clone(),
                    artifacts
                        .iter()
                        .map(|artifact| artifact.real.clone())
                        .collect(),
                )
            })
            .collect();
        let mut displayed = Vec::with_capacity(results.len());
        for (label, artifacts) in results {
            match self.target(&label)? {
                Target::Source(_) => continue,
                Target::Output(rule, _) => {
                    let shown_by_rule = requested.get(&rule.label).is_some_and(|files| {
                        artifacts
                            .iter()
                            .all(|artifact| files.contains(&artifact.real))
                    });
                    if shown_by_rule {
                        continue;
                    }
                }
                Target::Rule(_) => {}
            }
            let mut seen = HashSet::new();
            let artifacts = artifacts
                .into_iter()
                .filter(|artifact| !artifact.file.is_source && seen.insert(artifact.real.clone()))
                .collect();
            displayed.push((label, artifacts));
        }
        Ok(displayed)
    }

    /// Analysis and action planning of a build: the actions reachable from
    /// the requested targets' artifacts, validated before any execution.
    fn plan_build(&mut self, labels: &[Label]) -> Result<BuildPlan, String> {
        match self.plan_build_with_checkpoint(labels, None)? {
            root_checkpoint::Outcome::Continue(plan) => Ok(plan),
            root_checkpoint::Outcome::AcceptedQuery(_) => unreachable!("no checkpoint installed"),
        }
    }

    /// The targets an analysis test of the request can inspect with
    /// `Target.actions` (crate::target_actions): every label an attribute
    /// of a requested `rule(analysis_test = True)` target names (select()
    /// branches included), resolved in its package. A function of the
    /// requested labels and their (already loaded) packages, decided before
    /// the analysis, so a target's views never depend on the analysis
    /// order. Only these targets keep views: the others answer no field.
    fn inspected_targets(&self, labels: &[Label]) -> InspectedTargets {
        let mut inspected = HashSet::new();
        let mut every = false;
        for label in labels {
            let Some(rule) = self
                .packages
                .get(&label.package_id())
                .and_then(|package| package.get(label))
            else {
                continue;
            };
            let Some(custom) = rule.custom.as_ref() else {
                continue;
            };
            if !custom.declaration.analysis_test {
                continue;
            }
            // An attribute aspect that propagates (rules_cc's
            // `_propagating_testing_aspect`, `attr_aspects = ["*"]`) reads
            // `target.actions` of whatever it visits — an exec tool's
            // dependencies, toolchains, other packages — so every target of
            // the request keeps its actions (B32).
            every |= custom.schema.values().any(|spec| {
                spec.declaration
                    .aspect_definitions
                    .iter()
                    .any(|aspect| aspect.propagates)
            });
            for text in &rule.srcs {
                if let Ok(dependency) = self.resolve_rule_src(rule, text) {
                    inspected.insert(dependency);
                }
            }
            inspected.extend(custom.declaration.configurable_labels.iter().cloned());
            // A Starlark rule under test in the test's own package (always
            // loaded) may hand its dependencies' actions on (protobuf's
            // `attach_upb_aspect` returns `ctx.attr.dep.actions` in a
            // provider): its attribute labels are inspected too.
            for under_test in custom
                .declaration
                .configurable_labels
                .iter()
                .cloned()
                .chain(
                    rule.srcs
                        .iter()
                        .filter_map(|text| self.resolve_rule_src(rule, text).ok()),
                )
                .filter(|dependency| dependency.package_id() == label.package_id())
                .collect::<Vec<_>>()
            {
                let Some(dependency) = self
                    .packages
                    .get(&under_test.package_id())
                    .and_then(|package| package.get(&under_test))
                else {
                    continue;
                };
                let Some(dependency_custom) = dependency.custom.as_ref() else {
                    continue;
                };
                if dependency_custom.declaration.analysis_test {
                    continue;
                }
                for text in &dependency.srcs {
                    if let Ok(label) = self.resolve_rule_src(dependency, text) {
                        inspected.insert(label);
                    }
                }
                inspected.extend(
                    dependency_custom
                        .declaration
                        .configurable_labels
                        .iter()
                        .cloned(),
                );
            }
        }
        // An attribute naming an `alias` hands the test (and its aspects:
        // rules_testing's testing_aspect reads `target.actions`) the alias's
        // actual target (rules_kotlin's `//kotlin/compiler:btapi_runtime`,
        // B35), so a non-configurable `actual` of an alias whose package is
        // loaded is inspected too, chains followed.
        let mut pending: Vec<Label> = inspected.iter().cloned().collect();
        while let Some(label) = pending.pop() {
            let Some(rule) = self
                .packages
                .get(&label.package_id())
                .and_then(|package| package.get(&label))
            else {
                continue;
            };
            let (RuleKind::Native("alias"), Some(native)) = (&rule.kind, &rule.native) else {
                continue;
            };
            if native.configurable.contains_key("actual") {
                continue;
            }
            if let Some(crate::custom_rule::AttrValue::Label(Some(actual))) =
                native.attrs.get("actual")
                && let Ok(actual) = self.resolve_rule_src(rule, actual)
                && inspected.insert(actual.clone())
            {
                pending.push(actual);
            }
        }
        InspectedTargets {
            labels: inspected,
            every,
        }
    }

    /// Whether the analysis keeps `Target.actions` views of `label` in
    /// `config`: a target an analysis test of the request can inspect
    /// ([`Engine::inspected_targets`]), or any target of an analysis test's
    /// own configuration (a testing aspect that propagates reads
    /// `target.actions` of the subject's dependencies, B32).
    fn retains_actions(&self, label: &Label, config: ConfigId) -> bool {
        self.inspected_targets.contains(label)
            || self
                .configurations
                .get(config)
                .native
                .evaluating_for_analysis_test
    }

    fn plan_build_with_checkpoint(
        &mut self,
        labels: &[Label],
        checkpoint: Option<&mut root_checkpoint::Callback<'_>>,
    ) -> Result<root_checkpoint::Outcome<BuildPlan>, String> {
        // PROJECT.scl files of the requested targets (crate::project_files).
        if let Some(info) =
            crate::project_files::check(self.repositories.root("")?, &self.repositories, labels)?
        {
            crate::ui::eprint_event(&format!("INFO: {info}"));
        }
        self.inspected_targets = Arc::new(self.inspected_targets(labels));
        // BAZEL_RS_ANALYSIS / BAZEL_RS_EVAL_VERIFY (docs/EVALUATOR.md):
        // the walk below unless the evaluator is asked for.
        let mode = match self.eval_mode {
            Some(mode) => mode,
            None => eval::check_mode()?,
        };
        if self.eval_verifying.is_none() && self.eval_mode.is_none() && eval::verify::enabled() {
            return self.plan_build_verified(labels, checkpoint);
        }
        // The evaluator unless forced off or not covering the request
        // (eval::select: the walk then, silently).
        let evaluate = self.select_engine(mode, checkpoint.is_some()).evaluates();
        if !evaluate {
            return self.plan_build_selected(labels, checkpoint, false);
        }
        // An evaluator internal error names the workaround (an error
        // returned here, or a panic: crate::internal_error).
        let _scope = crate::internal_error::EvaluatorScope::enter();
        self.plan_build_selected(labels, checkpoint, true)
            .map_err(eval::select::with_workaround)
    }

    /// [`Self::plan_build_with_checkpoint`] on the engine selected:
    /// `evaluate`, phase 1 by the evaluator (docs/EVALUATOR.md), else the
    /// walk.
    fn plan_build_selected(
        &mut self,
        labels: &[Label],
        checkpoint: Option<&mut root_checkpoint::Callback<'_>>,
        evaluate: bool,
    ) -> Result<root_checkpoint::Outcome<BuildPlan>, String> {
        crate::progress::analysis_targets(labels);
        crate::perf_mark("plan.start");
        // The workspace status is computed at most once per build
        // (OnceLock), and recomputed by the NEXT build of this Engine —
        // each invocation runs the status script afresh (Bazel runs the
        // workspace status action on every build, WorkspaceStatusAction
        // executeUnconditionally). The per-build ActionPlanning state is
        // likewise dropped so its OnceLocks (client env) re-read.
        self.workspace_status_once = std::sync::OnceLock::new();
        self.action_planning = None;
        self.eval_async_phase2 = false;
        self.view_accesses.clear();
        self.view_artifacts.clear();
        self.build_info_actions.clear();
        self.keep_going_state = keep_going::State::default();
        self.keep_going_plan = None;
        self.input_failure = None;
        self.analysis_requested = labels.to_vec();
        self.analysis_failed_root = None;
        self.root_plan_offsets.clear();
        self.skipped_incompatible.clear();
        self.incompatible_errors.clear();
        // TargetPatternPhaseFunction.maybeReportDeprecation
        // (skyframe/TargetPatternPhaseFunction.java:255-275): every requested
        // rule whose `deprecation` is explicitly specified (package defaults
        // excluded, "" included), before analysis.
        self.track_requested(labels);
        for label in labels {
            self.report_pattern_deprecation(label);
        }
        // B84: the top-level target platform's `flags` (the top-level
        // configuration's key is created with them,
        // BuildConfigurationKeyProducer), resolved as analysis starts.
        self.apply_top_platform_flags()?;
        // Requested targets are analyzed in the top-level configuration;
        // generated files live under their own configuration's output root.
        let top = self.configurations.top();
        let mut plan = Plan::new();
        let mut configured = ConfiguredNodes::default();
        self.module_execution_platforms = None;
        self.registered_toolchains.clear();
        self.toolchain_cycle_reports.clear();
        self.registered_execution_platforms.clear();
        self.execution_platform_cycle_reports.clear();
        self.exec_configurations.clear();
        self.deferred_duplicates.clear();
        self.toolchain_contexts.clear();
        self.exec_group_contexts.clear();
        self.group_exec_configurations.clear();
        self.action_executions.clear();
        self.toolchain_implementations.clear();
        self.edge_configs.clear();
        self.rule_delegations.clear();
        self.configured_rules.clear();
        self.aspect_attribute_configs.clear();
        self.aspect_predicates.clear();
        self.aspect_attr_aspects.clear();
        self.aspect_toolchains.clear();
        self.action_planning = Some(ActionPlanning::default());
        // BuildConfigurationKeyProducer resolves an explicit --platforms
        // entry when the top-level configuration is created, before analysis
        // (analysis/producers/BuildConfigurationKeyProducer.java:126-145). A
        // target platform that comes from --host_platform (empty --platforms)
        // is resolved by each toolchain-resolving rule
        // (DependencyContextProducerWithCompatibilityCheck.java:96-110), and a
        // non-default --host_platform by their toolchain resolution
        // (resolve_execution_platform); the default host platform only where
        // a constraint needs it (docs/PLATFORMS.md).
        let top_configuration = self.configurations.top_configuration().clone();
        let target = top_configuration.native.target_platform().clone();
        // The evaluator (docs/EVALUATOR.md): phase 1 by the node bodies on
        // the pool, linearized by pass 1.
        let analyzed = if evaluate {
            // No phase-1 prefetch: the evaluator's Pkg nodes load the
            // packages (S2).
            // M5 (plan_timings): phase 1 is one outermost analysis span,
            // as the walk's analyses are.
            let timing = crate::plan_timings::enabled();
            self.analyze_depth += usize::from(timing);
            let timer = crate::plan_timings::StageTimer::start_outermost(
                crate::plan_timings::PlanStage::Analyze,
                u64::MAX,
                0,
                timing,
            );
            // The pool's units blocked on a repository have it fetched
            // ahead (crate::repository_speculation), as phase-1 prefetch's.
            let speculating = self.eval_pooled() && self.start_pattern_speculation();
            let analyzed = self
                .eval_phase1(labels, top, &mut configured, &mut plan, checkpoint)
                .and_then(|outcome| match outcome {
                    // The top-level aspects' phase 1: the walk's, after the
                    // requested targets (their state as the walk leaves it).
                    root_checkpoint::Outcome::Continue(()) => self
                        .analyze_top_level_aspects(labels, top, &mut configured, &mut plan)
                        .map(root_checkpoint::Outcome::Continue),
                    accepted => Ok(accepted),
                });
            if speculating {
                self.repositories.stop_speculation();
            }
            timer.finish();
            self.analyze_depth -= usize::from(timing);
            self.stop_prefetch();
            analyzed
        } else {
            if target != crate::configuration::default_host_platform()
                && target != top_configuration.native.host_platform
            {
                self.platform_info(&target, top, &mut configured, &mut plan)
                    .map_err(|error| error.target_text())?;
            }
            // Phase-1 prefetch (crate::prefetch) runs while the requested
            // targets are analyzed, and stops with phase 1 however it ends.
            self.start_prefetch(labels);
            let analyzed =
                self.analyze_requested(labels, top, &mut configured, &mut plan, checkpoint);
            if let Err(error) = &analyzed
                && eval::nodes::verify_phase1::enabled()
            {
                self.verify_phase1(labels, top, &configured, &plan, Some(error))?;
            }
            self.stop_prefetch();
            analyzed
        };
        if let root_checkpoint::Outcome::AcceptedQuery(graph) = analyzed? {
            // The live phase1 plan/nodes drop here; never export partial capture.
            return Ok(root_checkpoint::Outcome::AcceptedQuery(graph));
        }
        self.eval_observe_phase1(&plan, &configured);
        crate::progress::analysis_planned(plan.len());
        crate::perf_mark("plan.phase1_analysis_done");
        if !evaluate && eval::nodes::verify_phase1::enabled() {
            self.verify_phase1(labels, top, &configured, &plan, None)?;
        }
        // Alias-like targets and the end of their alias chain: dependents see
        // that target's label, kind and providers (AliasConfiguredTarget).
        let forwarded: BTreeMap<ConfiguredTargetKey, Label> = configured
            .iter()
            .filter(|(_, node)| node.actual.is_some())
            .map(|(key, _)| {
                (
                    key.clone(),
                    self.alias_chain(&configured, key.config, &key.label).1,
                )
            })
            .collect();
        self.ignored("")?;
        crate::perf_mark("plan.tail.forwarded");
        // Validate every command before executing any action (action
        // planning, crate::engine::ActionPlanning). The dry artifacts carry
        // the same exec paths as the actual generated files. Targets planned
        // early (a Starlark flag_values key, Self::plan_pending) are kept.
        let mut state = self.action_planning.take().unwrap_or_default();
        state.presize(&plan);
        let walked = self.plan_targets(&mut state, &mut plan, &mut configured, true);
        if let Err(error) = &walked {
            self.note_phase2_failure(labels, &plan, error);
        }
        walked?;
        crate::perf_mark("plan.tail.walked");
        // --keep_going: the requested targets whose analysis failed in
        // either phase (docs/KEEP_GOING.md), skipped from here on.
        let mut failed_labels = std::mem::take(&mut self.keep_going_state.failed_targets);
        if self.keep_going {
            // B123: each phase-2 failure's root causes, the failing rules
            // (one memo for every requested target).
            let mut causes_memo = Default::default();
            for label in labels {
                if failed_labels.contains_key(label) {
                    continue;
                }
                let failure = self
                    .keep_going_state
                    .phase2_failure(label, |key| self.rule_delegations.get(key).cloned());
                if let Some(dependency) = failure {
                    failed_labels.insert(label.clone(), dependency);
                    // (Recorded also without build events: the plan
                    // carries them, S1.)
                    if let Some(root) = self.keep_going_state.roots.get(label) {
                        let mut failed: Vec<(Label, String)> = Vec::new();
                        let mut seen = HashSet::new();
                        let owner = self.rule_delegations.get(root).cloned();
                        for key in std::iter::once(root).chain(owner.as_ref()) {
                            for cause in self
                                .keep_going_state
                                .own_causes(key, &mut causes_memo)
                                .iter()
                            {
                                if seen.insert(cause.clone()) {
                                    failed.push((cause.label.clone(), cause.config.to_string()));
                                }
                            }
                        }
                        crate::bep::note_failed_target_rules(label, &failed);
                    }
                }
            }
        }
        if crate::plan_timings::enabled() {
            // M5 report inputs: plan index -> label, and the dep graph by
            // plan index (rule_edges labels resolved to plan positions).
            let labels: Vec<String> = plan
                .iter()
                .map(|(key, _)| crate::rule_declarations::canonical_form(&key.label))
                .collect();
            let positions: HashMap<&ConfiguredTargetKey, u64> = plan
                .iter()
                .enumerate()
                .map(|(index, (key, _))| (key, index as u64))
                .collect();
            let mut edges: HashMap<u64, Vec<u64>> = HashMap::new();
            for (index, (key, rule)) in plan.iter().enumerate() {
                let mut deps = Vec::new();
                for edge in self.rule_edges(rule, key.config) {
                    if let Ok(label) = self.resolve_rule_src(rule, &edge.label) {
                        let dep = ConfiguredTargetKey::new(label, key.config);
                        if let Some(dep_index) = positions.get(&dep) {
                            deps.push(*dep_index);
                        }
                    }
                }
                if !deps.is_empty() {
                    edges.insert(index as u64, deps);
                }
            }
            crate::plan_timings::report(&labels, &edges);
            target_views::report();
        }
        // W0-A: retained-memory breakdown (BAZEL_RS_TIMING_ALLOC=1 only).
        alloc_report::report_if_enabled(self, &state, &plan, &configured);
        // String census (BAZEL_RS_STRING_CENSUS=1 only).
        string_census::report_if_enabled(self, &state, &plan, &configured);
        // N58: the top-level aspects of `--aspects` (and the appended
        // ValidateTarget of `--experimental_use_validation_aspect`) applied
        // to each requested target (ToplevelStarlarkAspectFunction): the
        // applications are planned here, before the action graph is taken
        // apart, and their merged views answer the output-group request.
        let aspect_defs = self.top_level_aspects_list()?;
        crate::perf_mark("plan.tail.aspects_listed");
        // AspectsList.validateTopLevelAspectsParameters (AspectsList.java:
        // 124-158), over the expanded list (required aspects included): a
        // mandatory parameter attribute needs a value, and every
        // --aspects_parameters key must be a parameter of some top-level
        // aspect.
        for aspect in &aspect_defs {
            if aspect.identity == crate::aspects::VALIDATION_ASPECT_IDENTITY {
                continue;
            }
            for (name, spec) in &aspect.declaration.attrs {
                if crate::aspects::is_parameter_attribute(name, spec)
                    && spec.mandatory
                    && !self.aspect_parameters.contains_key(name)
                {
                    return Err(format!(
                        "Missing mandatory attribute '{name}' for aspect '{}'.",
                        aspect.identity
                    ));
                }
            }
        }
        if !self.aspect_parameters.is_empty() {
            let mut known = BTreeSet::new();
            for aspect in &aspect_defs {
                if aspect.identity == crate::aspects::VALIDATION_ASPECT_IDENTITY {
                    continue;
                }
                for (name, spec) in &aspect.declaration.attrs {
                    if crate::aspects::is_parameter_attribute(name, spec) {
                        known.insert(name.clone());
                    }
                }
            }
            let unknown = self
                .aspect_parameters
                .keys()
                .filter(|key| !known.contains(*key))
                .cloned()
                .collect::<Vec<_>>();
            if !unknown.is_empty() {
                return Err(format!(
                    "Parameters '[{}]' are not parameters of any of the top-level aspects but they are specified in --aspects_parameters.",
                    unknown.join(", ")
                ));
            }
        }
        let mut top_level_aspects: BTreeMap<Label, (DependencyTarget, AspectApplications)> =
            BTreeMap::new();
        if !aspect_defs.is_empty() {
            for label in labels {
                if failed_labels.contains_key(label) {
                    continue;
                }
                if !matches!(self.target(label)?, Target::Rule(_) | Target::Output(..)) {
                    continue;
                }
                let mut planning = state.plan_state();
                let planned = self.plan_aspect_dependency(
                    &mut planning,
                    &mut configured,
                    label,
                    top,
                    aspect_defs.clone(),
                );
                let planned = match planned {
                    Err(error) if self.keep_going => {
                        self.keep_going_state.error(error);
                        failed_labels.insert(label.clone(), true);
                        continue;
                    }
                    planned => planned?,
                };
                top_level_aspects.insert(label.clone(), planned);
            }
        }
        // --keep_going: what follows serves the targets that analyzed.
        let all_labels = labels;
        let analyzed_labels: Vec<Label> =
            if failed_labels.is_empty() && self.skipped_incompatible.is_empty() {
                Vec::new()
            } else {
                labels
                    .iter()
                    .filter(|label| {
                        !failed_labels.contains_key(*label)
                            && !self.skipped_incompatible.contains(*label)
                    })
                    .cloned()
                    .collect()
            };
        let labels: &[Label] = if failed_labels.is_empty() && self.skipped_incompatible.is_empty() {
            labels
        } else {
            &analyzed_labels
        };
        // The top-level aspects above also run rule implementations
        // (N58); implementations and action planning end here.
        if crate::plan_timings::enabled() {
            // After the top-level aspects: their actions hold groups too.
            report_input_groups(&state.nodes, state.listed_tree_actions);
            // The memoized depset walks (process-wide) and the shared
            // inputs this build resolved from them.
            let (walks, files) = crate::starlark_types::flat_memo_stats();
            let memos = state.input_memos.values();
            let shared: usize = memos.iter().map(|shared| shared.artifacts.len()).sum();
            crate::snapshot::diag::line_fmt(format_args!(
                "PERF-MEMO walks={walks} walk_files={files} shared_inputs={} shared_artifacts={shared}",
                memos.len()
            ));
        }
        self.stop_analysis_pool();
        crate::perf_mark("plan.tail.pool_stop_only");
        crate::perf_mark("plan.tail.pool_stopped");
        // The prepares' memos (dependency views, Starlark Target values)
        // are not read again: no target is prepared after phase 2 (~/code:
        // ~250 MB, before the reachable plan's peak).
        // (On the planning dropper thread.)
        drop_elsewhere((
            std::mem::take(&mut state.views),
            std::mem::take(&mut state.target_identities),
            std::mem::take(&mut self.view_accesses),
            std::mem::take(&mut self.view_artifacts),
        ));
        // The tracker's lookup tables of keys and edges (nothing is reached
        // after phase 2; the index reads the lists).
        if let Some(tracker) = self.incremental.as_mut() {
            tracker.compact();
        }
        // What phase 2's workers and walks freed goes back to the system
        // before the reachable plan is built (it would wait for its decay
        // under the plan's peak), on the dropper thread after the drops.
        purge_elsewhere();
        crate::perf_mark("plan.tail.purged");
        if order_audit::enabled() {
            order_audit::report(&state, plan.len(), top);
        }
        crate::perf_mark("plan.phase2_actions_done");
        if eval::replay_bench::enabled() {
            eval::replay_bench::report(eval::replay_bench::Volume {
                plan: plan.len(),
                producers: state.producers.paths.len(),
                nodes: state.nodes.entries(),
                artifacts: state.artifact_index.shared.len(),
                declared: state.declared.len(),
                dry: state.dry.len(),
                providers: state.custom_providers.len(),
                runfiles_info: state.runfiles_info.len(),
                runfiles_nodes: state.runfiles_nodes.len(),
            });
        }
        if let Some(error) = self
            .cquery_capture
            .as_ref()
            .and_then(|capture| capture.replay_error())
        {
            return Err(error.to_owned());
        }
        if self.cquery_capture.is_some() {
            // aquery keeps the planned actions of the whole universe.
            self.aquery_top_level(labels, top, &state);
            self.aquery_tests(&state);
            self.aquery_nodes(&mut state.nodes);
            // Formatter facts (provider names, important files) are read
            // while the planning state is live; the graph keeps no providers.
            self.capture_cquery_facts(&mut state, &mut configured, all_labels);
            // Full provider analysis (including top-level aspects) succeeded.
            // Nothing below this boundary is part of configured querying.
            crate::perf_mark("cquery.analysis_done");
            return Ok(root_checkpoint::Outcome::Continue((
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )));
        }
        // N63 follow-up (BLOCKER 1): Bazel adds the workspace status
        // artifacts to artifactsToBuild UNCONDITIONALLY on every build
        // that executes (BuildView.createResult :647-650,675), so plan
        // the status node(s) once per executing invocation even when no
        // target consumed them (a failing script then fails a build whose
        // targets never touch the status). Skipped under --nobuild (no
        // execution phase). The artifacts are pushed onto `hidden` below
        // so the reachability prune keeps the node(s) without reporting
        // them as build outputs.
        let mut status_artifacts: Vec<Artifact> = Vec::new();
        if self.execute_build {
            let state_ref = state.plan_state();
            status_artifacts = self
                .ensure_workspace_status(
                    state_ref.workspace_status,
                    state_ref.nodes,
                    state_ref.producers,
                    state_ref.client_environment,
                    state_ref.status_client_environment,
                    state_ref.artifact_index,
                )?
                .to_vec();
        }
        crate::perf_mark("plan.tail.status");
        let ActionPlanning {
            dry,
            runfiles_info,
            mut artifact_index,
            declared,
            mut nodes,
            source_inputs,
            runfiles_nodes,
            custom_providers,
            validation,
            mut producers,
            client_environment,
            status_client_environment,
            mut workspace_status,
            provider_keys,
            delegations,
            native_output_groups,
            done: _,
            repositories,
            aspect_providers,
            aspect_target_identities,
            target_identities,
            views,
            input_groups,
            listed_tree_actions: _,
            input_memos,
            delegations_scanned: _,
            delegated_keys,
            walk_results,
            canonical_reads,
        } = state;
        // Not read again: the frozen walks' results, the sweep's reads and
        // the memoized walks' shared inputs (~0.15 s to drop on ~/code, at
        // the function's end before) go to the planning dropper thread.
        drop_elsewhere((walk_results, canonical_reads, input_memos, delegated_keys));
        // The top-level lookups below: a workspace status File no target
        // registered (only possible under --nobuild, which plans no status
        // action above) is registered by the lookup that reaches it.
        let mut resolve = |engine: &Engine, file: &File| {
            engine.indexed_artifact(
                file,
                &mut artifact_index,
                &mut workspace_status,
                &mut nodes,
                &mut producers,
                &client_environment,
                &status_client_environment,
            )
        };
        // BuildRequest.getTopLevelArtifactContext (BuildRequest.java:412-421)
        // with OutputGroupInfo.determineOutputGroups: the command's requested
        // output groups. `default` is the files to build; every other
        // requested group's files come from the target's OutputGroupInfo
        // (TopLevelArtifactHelper.getAllArtifactsToBuild, :196-248). Groups
        // whose name starts with `_` (validation, hidden top level) are
        // built but never reported as the build's outputs (:228-236);
        // `temp_files` is empty without --save_temps.
        let selected = self.selected_output_groups();
        let reports = |group: &str| !group.starts_with('_');
        let mut requested: Vec<(ConfiguredTargetKey, Artifact)> = Vec::new();
        // The built-but-unreported artifacts of hidden requested groups.
        let mut unreported = Vec::new();
        type Resolve<'a> = dyn FnMut(&File) -> Result<Option<Artifact>, String> + 'a;
        let group_artifacts = |key: &ConfiguredTargetKey,
                               label: &Label,
                               group: &str,
                               files: Vec<File>,
                               requested: &mut Vec<(ConfiguredTargetKey, Artifact)>,
                               unreported: &mut Vec<(ConfiguredTargetKey, Artifact)>,
                               resolve: &mut Resolve<'_>|
         -> Result<(), String> {
            for file in files {
                let artifact = resolve(&file)?.ok_or_else(|| {
                    format!(
                        "{label}: output group '{group}' file has no declared artifact identity: {}",
                        file.path
                    )
                })?;
                if reports(group) {
                    requested.push((key.clone(), artifact));
                } else {
                    unreported.push((key.clone(), artifact));
                }
            }
            Ok(())
        };
        // N58 reporting: `Aspect NAME of LABEL up-to-date:` with each
        // aspect's own artifacts in the requested (reportable) groups
        // (BuildResultPrinter.outputAspects); validation aspects are built
        // but never reported (partitionAspectKeys).
        let mut aspect_reports: Vec<(String, Label, Vec<Artifact>)> = Vec::new();
        // Each requested target's own (non-aspect) artifacts in the
        // requested reportable groups (TopLevelArtifactHelper
        // .getAllArtifactsToBuild over the target): its build result.
        let mut results: Vec<(Label, Vec<Artifact>)> = Vec::new();
        // The build event plan's output groups (crate::bep::plan): per
        // requested label, each reported group's indices into `requested`.
        let mut bep_groups: Vec<(Label, String, usize, usize)> = Vec::new();
        let runfiles_requested = selected.contains(crate::output_group_info::HIDDEN_TOP_LEVEL);
        // B43: the runfiles tree artifacts (`<exe>.runfiles`) a requested
        // group holds — a target's HIDDEN_TOP_LEVEL group is its own tree
        // when it has a RunfilesSupport (crate::runfiles::TargetRunfiles::
        // hidden_top_level), and a rule forwarding another's OutputGroupInfo
        // (with_cfg's frontend) holds that one's — by their owner's key,
        // listed on the first one met.
        let mut tree_owners: Option<crate::fast_hash::FxHashMap<File, ConfiguredTargetKey>> = None;
        for label in labels {
            let key = self.configurations.top_key(label.clone());
            let merged = top_level_aspects.get(label);
            let merged_view = merged.map(|(view, _)| view);
            let before_default = requested.len();
            let mut own: Vec<Artifact> = Vec::new();
            if selected.contains(crate::output_group_info::DEFAULT) {
                match merged_view {
                    // The merged files to build: the base target's plus every
                    // aspect's DefaultInfo.files (FileProvider merge).
                    Some(view) if !view.files.is_empty() => {
                        for file in &view.files {
                            let artifact = resolve(self, file)?.ok_or_else(|| {
                                format!(
                                    "{label}: aspect output has no declared artifact identity: {}",
                                    file.path
                                )
                            })?;
                            requested.push((key.clone(), artifact));
                        }
                        own.extend(self.artifacts(label, top, &dry, &declared)?);
                    }
                    _ => {
                        for artifact in self.artifacts(label, top, &dry, &declared)? {
                            own.push(artifact.clone());
                            requested.push((key.clone(), artifact));
                        }
                    }
                }
            }
            bep_groups.push((
                label.clone(),
                crate::output_group_info::DEFAULT.to_owned(),
                before_default,
                requested.len(),
            ));
            let group_key = self.output_group_key(label, top)?;
            for group in &selected {
                // HIDDEN_TOP_LEVEL is built like any hidden group: the
                // rule's own files in it (rules_cc's cc_library puts its
                // and its deps' objects there,
                // cc_helper._collect_library_hidden_top_level_artifacts)
                // and what the framework merged into it: the runfiles tree
                // of a target with a RunfilesSupport, else the default
                // runfiles' artifacts (both also added below).
                if matches!(
                    group.as_str(),
                    crate::output_group_info::DEFAULT | crate::output_group_info::TEMP_FILES
                ) {
                    continue;
                }
                // A merged aspect-configured target answers through its
                // merged OutputGroupInfo (mergeOutputGroupProviders).
                let base_files =
                    self.planned_output_group(&custom_providers, &validation, &group_key, group);
                let files = match merged_view.and_then(|view| {
                    view.providers
                        .get(crate::output_group_info::PROVIDER_ID)
                        .and_then(|value| crate::output_group_info::groups(value.value()))
                        .and_then(|groups| {
                            groups
                                .iter()
                                .find(|(name, _)| name == group)
                                .map(|(_, depset)| crate::output_group_info::depset_files(depset))
                        })
                }) {
                    // The base target's own group answers for the target
                    // result line even when an aspect added to it.
                    Some(files) if base_files.is_empty() => files,
                    _ => base_files.clone(),
                };
                // Building a runfiles tree artifact builds its runfiles
                // tree (RunfilesTreeAction's inputs: the mapping's
                // artifacts, the manifests): unreported, like the
                // requested target's own tree (built below with its
                // runfiles, so skipped here when the hidden group is).
                let mut files = files;
                if files
                    .iter()
                    .any(|file| !file.is_source && file.path.ends_with(".runfiles"))
                {
                    let owners = tree_owners.get_or_insert_with(|| {
                        runfiles_nodes
                            .keys()
                            .filter_map(|owner| {
                                let tree = runfiles_info.get(owner)?.runfiles_tree()?;
                                Some((tree.clone(), owner.clone()))
                            })
                            .collect()
                    });
                    let own = self
                        .output_group_key(forwarded.get(&key).unwrap_or(label), top)
                        .ok();
                    let mut kept = Vec::with_capacity(files.len());
                    for file in files {
                        let Some(owner) = owners.get(&file) else {
                            kept.push(file);
                            continue;
                        };
                        if runfiles_requested && own.as_ref() == Some(owner) {
                            continue;
                        }
                        let Some(support) = runfiles_nodes.get(owner) else {
                            continue;
                        };
                        let links = self.configured_runfiles_options(owner.config).links();
                        let tree = support.tree.iter().filter(|_| links);
                        for artifact in std::iter::once(&support.repo_mapping)
                            .chain(&support.manifest)
                            .chain(tree)
                            .chain(support.entries.iter().filter_map(|(_, a)| a.as_ref()))
                        {
                            unreported.push((key.clone(), artifact.clone()));
                        }
                    }
                    files = kept;
                }
                if reports(group) {
                    for file in &base_files {
                        own.extend(resolve(self, file)?);
                    }
                }
                let before_group = requested.len();
                group_artifacts(
                    &key,
                    label,
                    group,
                    files,
                    &mut requested,
                    &mut unreported,
                    &mut |file: &File| resolve(self, file),
                )?;
                if reports(group) {
                    bep_groups.push((label.clone(), group.clone(), before_group, requested.len()));
                }
            }
            // Per-aspect reports: each aspect's own artifacts in the
            // requested (reportable) groups, plus its DefaultInfo.files for
            // the default group (TopLevelArtifactHelper.getAllArtifactsToBuild
            // over the aspect value).
            if let Some((_, applications)) = merged {
                for (application, providers) in applications {
                    if application.aspect == crate::aspects::VALIDATION_ASPECT_IDENTITY {
                        continue;
                    }
                    let mut artifacts = Vec::new();
                    if selected.contains(crate::output_group_info::DEFAULT)
                        && let Some(value) =
                            providers.get(crate::providers::DEFAULT_INFO_PROVIDER_ID)
                        && let Some(files) = crate::starlark_types::default_files(value.value())
                            .map_err(|e| e.to_string())?
                    {
                        for file in files {
                            if let Some(artifact) = resolve(self, &file)? {
                                artifacts.push(artifact);
                            }
                        }
                    }
                    if let Some(groups) = providers
                        .get(crate::output_group_info::PROVIDER_ID)
                        .and_then(|value| crate::output_group_info::groups(value.value()))
                    {
                        for (name, depset) in groups {
                            if !selected.contains(name) || !reports(name) {
                                continue;
                            }
                            for file in crate::output_group_info::depset_files(depset) {
                                let artifact = resolve(self, &file)?.ok_or_else(|| {
                                    format!(
                                        "{label}: aspect output group '{name}' file has no declared artifact identity: {}",
                                        file.path
                                    )
                                })?;
                                artifacts.push(artifact);
                            }
                        }
                    }
                    // BuildResultPrinter.outputAspects names the aspect
                    // class (the descriptor without its parameters).
                    let class = aspect_defs
                        .iter()
                        .find(|aspect| aspect.descriptor == application.aspect)
                        .map_or_else(
                            || application.aspect.clone(),
                            |aspect| aspect.identity.clone(),
                        );
                    aspect_reports.push((class, label.clone(), artifacts));
                }
            }
            results.push((label.clone(), own));
        }
        let results = self.displayed_results(results)?;
        crate::perf_mark("plan.tail.toplevel.requested");
        // OutputGroupInfo.HIDDEN_TOP_LEVEL (RuleConfiguredTargetBuilder.java:156-171):
        // the default runfiles artifacts of requested targets are built too,
        // but not reported. The runfiles tree itself is not created (docs/RUNFILES.md).
        // An `--output_groups` override drops the group from the request
        // (determineOutputGroups), so the runfiles artifacts are not built.
        // A hidden artifact names its target by the index of the target's
        // key in `owners` (MEM4): one key per target, not one copy per
        // runfile of every requested executable.
        let mut owners = KeyTable::default();
        let mut hidden: Vec<(usize, Artifact)> = unreported
            .into_iter()
            .map(|(key, artifact)| (owners.index(key), artifact))
            .collect();
        // The workspace status artifacts of this executing build (above):
        // built but never reported (BuildView adds them to
        // artifactsToBuild, not to the reported outputs). Only artifacts
        // with a producer participate in reachability; under --nobuild
        // this list is empty.
        if let Some(first) = labels.first() {
            let owner = owners.index(self.configurations.top_key(first.clone()));
            for artifact in status_artifacts {
                if artifact.producer.is_some() {
                    hidden.push((owner, artifact));
                }
            }
        }
        let mut seen: crate::fast_hash::FxHashSet<(usize, File)> = requested
            .iter()
            .map(|(key, artifact)| (owners.index(key.clone()), artifact.file()))
            .collect();
        seen.extend(
            hidden
                .iter()
                .map(|(owner, artifact)| (*owner, artifact.file())),
        );
        let mut top_baselines: Vec<(String, Artifact)> = Vec::new();
        // crate::snapshot::derive: the hidden artifacts before this loop
        // (hidden output groups) are every label's; the loop's build-mode
        // additions and the side run plans of test rules not run are
        // collected per label.
        let derive_recording = self.derive_recording;
        let initial_hidden = hidden.len();
        let mut derive_build: HashMap<Label, BTreeSet<String>> = HashMap::new();
        let mut derive_side: BTreeMap<Label, (RunPlan, BTreeSet<String>)> = BTreeMap::new();
        // The requested targets' runfiles artifacts (the hidden top-level
        // group), listed, resolved and deduplicated per target on workers
        // (plan B4); the loop below takes them in label order.
        crate::perf_mark("plan.tail.toplevel.seen");
        let mut top_runfiles = if runfiles_requested {
            let mut actual_keys = Vec::with_capacity(labels.len());
            for label in labels {
                let key = self.configurations.top_key(label.clone());
                let actual = forwarded.get(&key).unwrap_or(label);
                // An error stops here; the loop reports it at its label.
                match self.output_group_key(actual, top) {
                    Ok(actual_key) => actual_keys.push((key, actual_key)),
                    Err(_) => break,
                }
            }
            top_level_runfiles(
                &actual_keys,
                &runfiles_info,
                &artifact_index,
                &requested,
                &hidden,
                &owners,
                self.loading_phase_threads,
            )
        } else {
            Vec::new()
        };
        let mut resolve = |engine: &Engine, file: &File| {
            engine.indexed_artifact(
                file,
                &mut artifact_index,
                &mut workspace_status,
                &mut nodes,
                &mut producers,
                &client_environment,
                &status_client_environment,
            )
        };
        crate::perf_mark("plan.tail.toplevel.runfiles");
        let mut spent_taken = Vec::with_capacity(labels.len());
        // Room for the listed runfiles artifacts (no regrowth moves).
        hidden.reserve(
            top_runfiles
                .iter()
                .flatten()
                .map(|listed| listed.artifacts.len())
                .sum(),
        );
        for (position, label) in labels.iter().enumerate() {
            let key = self.configurations.top_key(label.clone());
            let actual = forwarded.get(&key).unwrap_or(label);
            let owner = owners.index(key.clone());
            let actual_key = self.output_group_key(actual, top)?;
            // This target's runfiles artifacts taken (`seen` holds the rest).
            let mut taken = crate::fast_hash::FxHashSet::default();
            if runfiles_requested && let Some(runfiles) = runfiles_info.get(&actual_key) {
                match top_runfiles.get_mut(position).and_then(Option::take) {
                    Some(listed) => {
                        // Every one resolved and new (the ones `seen` holds
                        // are in the requested or hidden lists noted below).
                        taken = listed.taken;
                        if derive_recording {
                            let ids = derive_build.entry(label.clone()).or_default();
                            for artifact in &listed.artifacts {
                                derive_note(ids, artifact);
                            }
                        }
                        hidden.extend(
                            listed
                                .artifacts
                                .into_iter()
                                .map(|artifact| (owner, artifact)),
                        );
                    }
                    None => {
                        for file in runfiles.default_runfiles().all_artifacts() {
                            let artifact = resolve(self, &file)?.ok_or_else(|| {
                                format!(
                                    "{label}: runfiles file has no declared artifact identity: {}",
                                    file.path
                                )
                            })?;
                            if derive_recording {
                                derive_note(
                                    derive_build.entry(label.clone()).or_default(),
                                    &artifact,
                                );
                            }
                            if seen.insert((owner, artifact.file())) {
                                hidden.push((owner, artifact));
                            }
                        }
                    }
                }
            }
            let mut seen_insert =
                |pair: (usize, File)| !taken.contains(&pair.1) && seen.insert(pair);
            // N23f: the runfiles tree artifact of an executable
            // (RuleConfiguredTargetBuilder.java:144-158): RunfilesTreeAction
            // needs the MANIFEST (SymlinkTreeAction, --build_runfile_links),
            // or the input manifest, and the repository mapping manifest.
            // `run` always creates the tree (RunCommand.ensureRunfilesBuilt).
            // CoverageReportActionBuilder.getBaselineCoverageArtifacts: the
            // baseline coverage of every top-level target is built for the
            // combined report.
            if crate::coverage::settings().combined_report
                && self.configurations.get(top).native.collect_code_coverage
                && let Some(info) = custom_providers
                    .get(&actual_key)
                    .and_then(|providers| providers.get(crate::instrumented_files::PROVIDER_ID))
                    .and_then(|info| crate::instrumented_files::collected(info.value()))
            {
                for item in info.baseline.flatten() {
                    let crate::starlark_types::Item::File(file) = item else {
                        continue;
                    };
                    let artifact = resolve(self, file)?.ok_or_else(|| {
                        format!(
                            "{label}: baseline coverage file has no declared artifact: {}",
                            file.path
                        )
                    })?;
                    if seen_insert((owner, artifact.file())) {
                        hidden.push((owner, artifact.clone()));
                    }
                    if !top_baselines.iter().any(|(path, _)| *path == file.path) {
                        top_baselines.push((file.path.clone(), artifact));
                    }
                }
            }
            let options = self.configured_runfiles_options(actual_key.config);
            if (runfiles_requested || self.run_requests.contains(label))
                && let Some(support) = runfiles_nodes.get(&actual_key)
            {
                let running = self.run_requests.contains(label) && self.run_trees;
                let mut artifacts = vec![support.repo_mapping.clone()];
                artifacts.extend(support.manifest.clone());
                if options.links() || running {
                    artifacts.extend(support.tree.clone());
                }
                for artifact in artifacts {
                    if seen_insert((owner, artifact.file())) {
                        hidden.push((owner, artifact));
                    }
                }
            }
            if self.run_requests.contains(label) {
                let files_to_run = runfiles_info
                    .get(&actual_key)
                    .and_then(|runfiles| runfiles.files_to_run.clone());
                let executable = match runfiles_nodes.get(&actual_key) {
                    Some(support) => Some(support.executable.clone()),
                    None => match files_to_run.as_ref().and_then(|f| f.executable()) {
                        Some(file) => Some(resolve(self, file)?.ok_or_else(|| {
                            format!(
                                "{label}: executable has no declared artifact: {}",
                                file.path
                            )
                        })?),
                        // A file target: its own (single) artifact.
                        None if !runfiles_info.contains_key(&actual_key) => {
                            let artifacts = self.artifacts(actual, top, &dry, &declared)?;
                            match artifacts.as_slice() {
                                [single] => Some(single.clone()),
                                _ => None,
                            }
                        }
                        None => None,
                    },
                };
                if let Some(executable) = &executable
                    && seen_insert((owner, executable.file()))
                {
                    hidden.push((owner, executable.clone()));
                }
                // The published runfiles entries (staged by content) are
                // built like the runfiles tree a test action consumes
                // (TestActionBuilder.java:255-257), also when neither the
                // tree nor the manifest is (--nobuild_runfile_manifests with
                // an --output_groups override dropping the runfiles group).
                for artifact in runfiles_nodes
                    .get(&actual_key)
                    .into_iter()
                    .flat_map(|support| &support.entries)
                    .filter_map(|(_, artifact)| artifact.as_ref())
                {
                    if seen_insert((owner, artifact.file())) {
                        hidden.push((owner, artifact.clone()));
                    }
                }
                let mut settings = runfiles_info
                    .get(&actual_key)
                    .map(|runfiles| runfiles.run.clone())
                    .unwrap_or_default();
                // Also for source-file run targets (no RunfilesSupport).
                settings.runfiles_options = Some(options);
                let plan = RunPlan {
                    executable,
                    // Only a built tree is published (build_requests): `run`
                    // always builds it, `test` only with the target under
                    // --build_runfile_links (above); the test runner stages
                    // runfiles by content and never reads it.
                    tree: runfiles_nodes
                        .get(&actual_key)
                        .filter(|_| self.run_trees || options.links())
                        .and_then(|support| support.tree.clone()),
                    entries: runfiles_nodes
                        .get(&actual_key)
                        .map(|support| support.entries.clone()),
                    settings,
                    config: actual_key.config,
                    completion: Vec::new(),
                    coverage: None,
                    baselines: Vec::new(),
                };
                let mut plan = plan;
                // A coverage test action's inputs are built with the test
                // (TestActionBuilder.java:292-372).
                if let Some(coverage) = runfiles_info
                    .get(&actual_key)
                    .and_then(|runfiles| runfiles.test_coverage.clone())
                {
                    let mut inputs = Vec::new();
                    for file in &coverage.inputs {
                        let artifact = resolve(self, file)?.ok_or_else(|| {
                            format!(
                                "{label}: coverage input has no declared artifact: {}",
                                file.path
                            )
                        })?;
                        if seen_insert((owner, artifact.file())) {
                            hidden.push((owner, artifact.clone()));
                        }
                        inputs.push((file.path.clone(), artifact));
                    }
                    plan.coverage = Some((coverage, inputs));
                }
                self.run_plans.insert(label.clone(), plan);
            }
            if derive_recording {
                let options = self.configured_runfiles_options(actual_key.config);
                let support = runfiles_nodes.get(&actual_key);
                let ids = derive_build.entry(label.clone()).or_default();
                // The runfiles support files a target that is not run
                // builds (the block above, `running` false).
                if runfiles_requested && let Some(support) = support {
                    derive_note(ids, &support.repo_mapping);
                    if let Some(manifest) = &support.manifest {
                        derive_note(ids, manifest);
                    }
                    if options.links()
                        && let Some(tree) = &support.tree
                    {
                        derive_note(ids, tree);
                    }
                }
                // A test rule this build does not run: what running it in
                // a `test` would add (the blocks above with the label a
                // run request and `trees` false), on the side.
                let is_test = !self.run_requests.contains(label)
                    && !self.skipped_incompatible.contains(label)
                    && matches!(self.target(label), Ok(Target::Rule(rule)) if test_rule_properties(&rule).is_some());
                let runfiles = runfiles_info.get(&actual_key);
                if is_test
                    && let Some(support) = support
                    && runfiles.is_none_or(|runfiles| runfiles.test_coverage.is_none())
                {
                    let mut extra = BTreeSet::new();
                    derive_note(&mut extra, &support.repo_mapping);
                    if let Some(manifest) = &support.manifest {
                        derive_note(&mut extra, manifest);
                    }
                    if options.links()
                        && let Some(tree) = &support.tree
                    {
                        derive_note(&mut extra, tree);
                    }
                    derive_note(&mut extra, &support.executable);
                    for artifact in support
                        .entries
                        .iter()
                        .filter_map(|(_, artifact)| artifact.as_ref())
                    {
                        derive_note(&mut extra, artifact);
                    }
                    let mut settings = runfiles
                        .map(|runfiles| runfiles.run.clone())
                        .unwrap_or_default();
                    settings.runfiles_options = Some(options);
                    let plan = RunPlan {
                        executable: Some(support.executable.clone()),
                        tree: support.tree.clone().filter(|_| options.links()),
                        entries: Some(support.entries.clone()),
                        settings,
                        config: actual_key.config,
                        completion: Vec::new(),
                        coverage: None,
                        baselines: Vec::new(),
                    };
                    derive_side.insert(label.clone(), (plan, extra));
                }
            }
            // (Dropped on the dropper thread: many files each.)
            spent_taken.push(taken);
        }
        drop_elsewhere(spent_taken);
        // The top-level deduplication's set (one entry per artifact).
        drop_elsewhere(seen);
        if derive_recording {
            let mut roots = DeriveRoots::default();
            let mut own: HashMap<&Label, BTreeSet<String>> = HashMap::new();
            for (key, artifact) in &requested {
                derive_note(own.entry(&key.label).or_default(), artifact);
            }
            // (By owner, each owner's label's slot found once: hundreds of
            // thousands of hidden artifacts.)
            let mut slots: crate::fast_hash::FxHashMap<&Label, usize> =
                crate::fast_hash::FxHashMap::default();
            let slot_of: Vec<usize> = owners
                .keys
                .iter()
                .map(|key| {
                    let next = slots.len();
                    *slots.entry(&key.label).or_insert(next)
                })
                .collect();
            let mut initial_sets: Vec<BTreeSet<String>> = vec![BTreeSet::new(); slots.len()];
            let mut all_sets: Vec<BTreeSet<String>> = vec![BTreeSet::new(); slots.len()];
            // (One action's files are mostly together: the same producer
            // as the one before is noted already.)
            let mut previous: Option<(usize, bool, &str)> = None;
            for (index, (owner, artifact)) in hidden.iter().enumerate() {
                let slot = slot_of[*owner];
                let initial = index < initial_hidden;
                let producer = artifact.producer.as_ref().map(|(id, _)| id.as_str());
                if let Some(id) = producer
                    && previous == Some((slot, initial, id))
                {
                    continue;
                }
                if initial {
                    derive_note(&mut initial_sets[slot], artifact);
                }
                derive_note(&mut all_sets[slot], artifact);
                previous = producer.map(|id| (slot, initial, id));
            }
            let initial: HashMap<&Label, BTreeSet<String>> = slots
                .iter()
                .map(|(label, slot)| (*label, std::mem::take(&mut initial_sets[*slot])))
                .filter(|(_, ids)| !ids.is_empty())
                .collect();
            let all: HashMap<&Label, BTreeSet<String>> = slots
                .iter()
                .map(|(label, slot)| (*label, std::mem::take(&mut all_sets[*slot])))
                .filter(|(_, ids)| !ids.is_empty())
                .collect();
            for label in labels {
                let mut build = own.get(label).cloned().unwrap_or_default();
                build.extend(initial.get(label).into_iter().flatten().cloned());
                build.extend(derive_build.remove(label).into_iter().flatten());
                if self.run_requests.contains(label) {
                    let mut run = own.get(label).cloned().unwrap_or_default();
                    run.extend(all.get(label).into_iter().flatten().cloned());
                    roots.run.insert(label.clone(), run);
                } else if let Some((plan, extra)) = derive_side.remove(label) {
                    let mut run = build.clone();
                    run.extend(extra);
                    roots.run.insert(label.clone(), run);
                    roots.side.insert(label.clone(), plan);
                }
                roots.build.insert(label.clone(), build);
            }
            self.derive_roots = Some(roots);
        }
        if let Some(plan) = self
            .run_plans
            .values_mut()
            .find(|plan| plan.coverage.is_some())
        {
            plan.baselines = std::mem::take(&mut top_baselines);
        }
        // PERF(TEST): what each run target's completion builds — the
        // producers of its requested and hidden top-level artifacts
        // (TargetCompletionValue; a test action waits for it,
        // TestCompletionFunction.java:55). The workspace status artifacts
        // ride on the first label's key but belong to no target.
        if !self.run_plans.is_empty() {
            let mut completions: HashMap<ConfiguredTargetKey, BTreeSet<&str>> = self
                .run_plans
                .keys()
                .map(|label| (self.configurations.top_key(label.clone()), BTreeSet::new()))
                .collect();
            let hidden_keyed = hidden
                .iter()
                .map(|(owner, artifact)| (&owners.keys[*owner], artifact));
            for (owner, artifact) in requested
                .iter()
                .map(|(key, a)| (key, a))
                .chain(hidden_keyed)
            {
                if let Some(completion) = completions.get_mut(owner)
                    && let Some((id, _)) = &artifact.producer
                    && !id.starts_with(crate::request::STATUS_ID_PREFIX)
                {
                    completion.insert(id);
                }
            }
            for (label, plan) in self.run_plans.iter_mut() {
                let key = self.configurations.top_key(label.clone());
                if let Some(completion) = completions.get(&key) {
                    plan.completion = completion.iter().map(|id| (*id).to_owned()).collect();
                }
            }
        }
        // Incremental analysis keeps the plan's other reachability roots
        // (crate::snapshot::incremental: a splice prunes like this does).
        if self.tracking() {
            let positions: HashMap<&Label, usize> = all_labels
                .iter()
                .enumerate()
                .map(|(position, label)| (label, position))
                .collect();
            // (Each pair once: one action produces many files.)
            let mut seen: crate::fast_hash::FxHashSet<(Option<usize>, &str)> =
                crate::fast_hash::FxHashSet::default();
            let mut previous: Option<(Option<usize>, &str)> = None;
            let demand = hidden
                .iter()
                .filter_map(|(owner, artifact)| {
                    let (id, _) = artifact.producer.as_ref()?;
                    let position = if id.starts_with(crate::request::STATUS_ID_PREFIX) {
                        None
                    } else {
                        Some(positions.get(&owners.keys[*owner].label).copied()?)
                    };
                    // (The pair before is most often the same: one
                    // action's files are mostly together.)
                    if previous == Some((position, id.as_str())) {
                        return None;
                    }
                    previous = Some((position, id.as_str()));
                    seen.insert((position, id.as_str()))
                        .then(|| (position, id.to_string()))
                })
                .collect();
            drop(seen);
            self.track_demand(demand);
        }
        crate::perf_mark("plan.tail.toplevel");
        // Analyze everything first, but execute only the actions reachable from
        // requested outputs. Empty DefaultInfo must not execute unused actions.
        // Lookups only (hashed): the reachable set, not its order, matters.
        let mut todo = requested
            .iter()
            .map(|(_, artifact)| artifact)
            .chain(hidden.iter().map(|(_, artifact)| artifact))
            .filter_map(|artifact| artifact.producer.as_ref().map(|(id, _)| id.as_str()))
            .collect::<Vec<&str>>();
        // Every reported aspect artifact is built too, also one of an output
        // group the base target shares (whose `requested` files are the base
        // target's only, above): CompletionFunction builds each top-level
        // aspect's own artifactsToBuild (getValueAndArtifactsToBuild,
        // CompletionFunction.java:362-376).
        todo.extend(
            aspect_reports
                .iter()
                .flat_map(|(_, _, artifacts)| artifacts)
                .filter_map(|artifact| artifact.producer.as_ref().map(|(id, _)| id.as_str())),
        );
        // By reference (the ids live in `nodes` and the artifacts): the
        // reachable set, then a mask over `nodes` in order.
        // Each id's last node (the one whose dependencies are followed)
        // marks the id reached.
        let mut keep = vec![false; nodes.len()];
        let mut position_of: crate::fast_hash::FxHashMap<&str, usize> =
            crate::fast_hash::FxHashMap::with_capacity_and_hasher(nodes.len(), Default::default());
        // The earlier nodes of an id planned twice (rare).
        let mut repeated: Vec<usize> = Vec::new();
        for (position, node) in nodes.iter().enumerate() {
            if let Some(earlier) = position_of.insert(node.action.id.as_str(), position) {
                repeated.push(earlier);
            }
        }
        // The roots' and every node's dependencies' positions, looked up on
        // workers; the walk over them below is the id walk's, in its order.
        // An id with no node (an error if it is reached) walks by id
        // instead, as before, for the same error.
        let resolved = reachable_positions(&nodes, &todo, &position_of, self.loading_phase_threads);
        match resolved {
            Some((roots, offsets, dependencies)) => {
                let mut stack = roots;
                while let Some(position) = stack.pop() {
                    let position = position as usize;
                    if !keep[position] {
                        keep[position] = true;
                        stack.extend_from_slice(
                            &dependencies
                                [offsets[position] as usize..offsets[position + 1] as usize],
                        );
                    }
                }
            }
            None => {
                while let Some(id) = todo.pop() {
                    let position = *position_of
                        .get(id)
                        .ok_or_else(|| format!("missing producing action: {id}"))?;
                    if !keep[position] {
                        keep[position] = true;
                        todo.extend(
                            nodes[position]
                                .all_dependencies()
                                .map(|dependency| dependency.action_id.as_str()),
                        );
                    }
                }
            }
        }
        // The runfiles supports of the tools the reached actions stage are
        // built with them (B49, PlannedAction::tool_runfiles_support_ids);
        // their own inputs are the trees' entries, already reached, so one
        // round reaches everything but the walk repeats until it is stable.
        loop {
            let mut stack: Vec<usize> = nodes
                .iter()
                .zip(&keep)
                .filter(|(node, kept)| **kept && !node.groups.is_empty())
                .flat_map(|(node, _)| node.tool_runfiles_support_ids())
                .filter_map(|id| position_of.get(id.as_str()).copied())
                .filter(|position| !keep[*position])
                .collect();
            if stack.is_empty() {
                break;
            }
            while let Some(position) = stack.pop() {
                if !keep[position] {
                    keep[position] = true;
                    for dependency in nodes[position].all_dependencies() {
                        let id = dependency.action_id.as_str();
                        stack.push(
                            *position_of
                                .get(id)
                                .ok_or_else(|| format!("missing producing action: {id}"))?,
                        );
                    }
                }
            }
        }
        let reached = |id: &str| position_of.get(id).is_some_and(|position| keep[*position]);
        // An id planned twice keeps every node of it (as the id set did).
        let repeated_kept: Vec<usize> = repeated
            .into_iter()
            .filter(|earlier| reached(nodes[*earlier].action.id.as_str()))
            .collect();
        // The runfiles supports whose manifest action is executed (their
        // prefix conflicts are reported below).
        let executed_supports: Vec<&RunfilesNodes> = runfiles_nodes
            .values()
            .filter(|support| {
                support
                    .manifest
                    .as_ref()
                    .and_then(|manifest| manifest.producer.as_ref())
                    .is_some_and(|(id, _)| reached(id.as_str()))
            })
            .collect();
        for earlier in repeated_kept {
            keep[earlier] = true;
        }
        drop(position_of);
        // The unreachable nodes are dropped on a thread of their own.
        let mut position = 0;
        let unreachable: Vec<PlannedAction> = nodes
            .extract_if(.., |_| {
                let drop_it = !keep[position];
                position += 1;
                drop_it
            })
            .collect();
        crate::perf_mark("plan.tail.pruned.reached");
        drop_elsewhere(unreachable);
        crate::perf_mark("plan.tail.pruned");
        // The console identity of each action's owner (ActionOwner,
        // crate::action_console): the configured target's or aspect
        // application's, shared by all its actions.
        // With the execution platform it resolved to (PlatformInfo.label,
        // `# Execution platform:` of --verbose_failures).
        {
            let mut platforms: HashMap<Label, String> = HashMap::new();
            let mut stamped: HashMap<(String, String), crate::shared_path::SharedPath> =
                HashMap::new();
            for node in nodes.iter_mut() {
                if node.action.extra.owner.is_some() {
                    continue;
                }
                let id = node.action.id.as_str();
                let owner_id = id.rsplit_once('#').map_or(id, |(owner, _)| owner);
                let Some((owner_id, base)) = self
                    .console_owners
                    .get_key_value(owner_id)
                    .or_else(|| self.console_owners.get_key_value(id))
                else {
                    continue;
                };
                let label = self
                    .action_executions
                    .get(id)
                    .map(|execution| execution.platform.clone())
                    .or_else(|| Label::parse_canonical(&node.action.remote_platform.label).ok())
                    .unwrap_or_else(crate::configuration::default_host_platform);
                let platform = platforms
                    .entry(label)
                    .or_insert_with_key(|label| {
                        match self.aquery_platform_info(label) {
                            Some(info) => crate::rule_declarations::canonical_form(&info.label),
                            // The default --host_platform, an alias of
                            // @platforms//host (PlatformOptions.java:46-56)
                            // planning never analyzes.
                            None if *label == crate::configuration::default_host_platform() => {
                                "@@platforms//host:host".to_owned()
                            }
                            None => crate::rule_declarations::canonical_form(label),
                        }
                    })
                    .clone();
                let packed = stamped
                    .entry((owner_id.clone(), platform))
                    .or_insert_with_key(|(_, platform)| {
                        crate::action_console::with_platform(base, platform)
                    });
                node.action.extra.owner = Some(packed.clone());
            }
        }
        // SourceManifestAction.newDeterministicWriter (:233-273): prefix
        // conflicts of an executed manifest action are events at the
        // owner's location, errors under ConflictPolicy.ERROR.
        crate::perf_mark("plan.tail.owners");
        // (Found reached by the prune above.)
        for support in executed_supports {
            for message in &support.conflicts {
                let text = located(support.location.as_deref(), message.clone());
                if support.conflict_error {
                    self.errors.push(text);
                } else {
                    self.warnings.push(text);
                }
            }
        }
        // Missing declared source files fail only where needed: as requested
        // outputs or as inputs of an executed action (ArtifactFunction
        // "missing input file", skyframe/ArtifactFunction.java:79-90, 404-430;
        // ActionExecutionFunction.createSourceErrorCodeAndMessage,
        // skyframe/ActionExecutionFunction.java:1543-1583).
        let missing_sources = self.missing_sources.clone();
        // Looked up for every source input of every action: hashed, with
        // `Path` equality (crate::path_key).
        let missing_lookup: HashMap<
            crate::path_key::PathKey<'_>,
            &Label,
            crate::path_key::FastState,
        > = missing_sources
            .iter()
            .map(|(path, label)| (crate::path_key::PathKey(path), label))
            .collect();
        let source_directories = self.source_directories.clone();
        // Most paths are neither: a cheap prefilter first (crate::path_key).
        let may_name_either = crate::path_key::PathFilter::new(
            missing_sources
                .keys()
                .chain(source_directories.keys())
                .map(PathBuf::as_path),
        );
        let missing = |real: &Path| {
            if !may_name_either.may_contain(real) {
                return None;
            }
            missing_lookup
                .get(&crate::path_key::PathKey(real))
                .filter(|_| crate::observed_fs::symlink_metadata(real).is_err())
                .map(|label| crate::rule_declarations::canonical_form(label))
        };
        // Source directories (source artifacts naming a directory) are
        // tracked by content like Bazel 9.3's default
        // (TrackSourceDirectoriesFlag; ArtifactFunction.createSourceValue,
        // skyframe/ArtifactFunction.java:274-364): an action input is keyed
        // by everything below it and staged as a real directory
        // (crate::action, ActionExtra::source_directories); a requested
        // output or runfile needs nothing built. An executing build
        // traverses each one it needs and fails like Bazel's traversal
        // (crate::source_directories), reported like a missing input file
        // (docs/SOURCE_DIRECTORIES.md).
        let directory_lookup: crate::path_key::PathSet<'_> = source_directories
            .keys()
            .map(|path| crate::path_key::PathKey(path))
            .collect();
        let in_directories = |real: &Path| {
            may_name_either.may_contain(real)
                && directory_lookup.contains(&crate::path_key::PathKey(real))
        };
        let is_directory = |real: &Path| in_directories(real) && crate::observed_fs::is_dir(real);
        // PA-1: a tool runfiles tree's shared group holding a source
        // directory is listed in the node (exactly what planning lists
        // without sharing), so its destination is marked like an own input.
        let mut directory_groups: HashMap<*const scheduler::InputGroup, bool> = HashMap::new();
        // Without source directories nothing is marked; a node none of whose
        // paths names one (found on workers, plan B4) marks nothing either.
        let candidates = if directory_lookup.is_empty() {
            Vec::new()
        } else {
            let mut group_hits: crate::fast_hash::FxHashMap<usize, bool> = Default::default();
            for group in nodes.iter().flat_map(|node| &node.groups) {
                group_hits
                    .entry(Arc::as_ptr(group) as usize)
                    .or_insert_with(|| group.sources.iter().any(|real| in_directories(real)));
            }
            positions_where(&nodes, self.loading_phase_threads, |node| {
                node.groups
                    .iter()
                    .any(|group| group_hits[&(Arc::as_ptr(group) as usize)])
                    || node
                        .action
                        .inputs
                        .iter()
                        .any(|(real, _)| in_directories(real))
            })
        };
        for position in candidates {
            let node = &mut nodes[position];
            let holds_directory = node.groups.iter().any(|group| {
                *directory_groups
                    .entry(Arc::as_ptr(group))
                    .or_insert_with(|| group.sources.iter().any(|real| is_directory(real)))
            });
            if holds_directory {
                *node = node.flattened();
            }
            let marked: Vec<PathBuf> = node
                .action
                .inputs
                .iter()
                .filter(|(real, _)| is_directory(real))
                .map(|(_, exec)| exec.to_path_buf())
                .collect();
            node.action.extra.source_directories.extend(marked);
        }
        crate::perf_mark("plan.tail.sources");
        let main_ignored = self.ignored("")?;
        // Each needed directory is traversed once; its separate error
        // events (a symlink chain) are reported once, before the errors.
        let mut traversals: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
        let mut events: Vec<String> = Vec::new();
        let execute_build = self.execute_build;
        // `bazel-rs affected`'s saved head planning (`--nobuild`) traverses
        // what an executing build would, without failing: a traversal
        // failure only keeps an executing build from deriving from it.
        let check_directories = !execute_build && {
            // snapshot-unrecorded: set only in affected's saved head planning, keyed by its scope and never looked up by key (snapshot::Mode::from_env); the traversals' reads are recorded.
            std::env::var_os(crate::affected::SAVE_VAR).is_some()
        };
        let unchecked = std::cell::Cell::new(false);
        let mut traversal_error = |real: &Path| -> Option<String> {
            if !(execute_build || check_directories) || !is_directory(real) {
                return None;
            }
            traversals
                .entry(real.to_path_buf())
                .or_insert_with(|| {
                    // The owner label (the first of the labels naming it,
                    // N28d).
                    let label = source_directories.get(real)?.iter().next()?;
                    let root_relative = if label.package.is_empty() {
                        label.name.to_string()
                    } else {
                        format!("{}/{}", label.package, label.name)
                    };
                    let boundaries = crate::source_directories::Boundaries {
                        ignored: &main_ignored,
                    };
                    let error = crate::source_directories::traversal_error(
                        real,
                        &crate::rule_declarations::canonical_form(label),
                        &root_relative,
                        label.repository.is_empty().then_some(&boundaries),
                    )?;
                    if !execute_build {
                        unchecked.set(true);
                        return None;
                    }
                    events.extend(error.events);
                    Some(error.message)
                })
                .clone()
        };
        // PA-1: a node's source inputs are its own followed by its shared
        // groups' (SourceInputs::listed_where). A group none of whose sources is
        // a source directory or a missing file adds nothing to either check
        // below, so only a node holding such a group lists them all.
        let mut flagged_groups: HashSet<*const scheduler::InputGroup> = HashSet::new();
        let mut seen_groups: HashSet<*const scheduler::InputGroup> = HashSet::new();
        for sources in nodes
            .iter()
            .filter_map(|node| source_inputs.get(&node.action.id))
        {
            for group in &sources.groups {
                if seen_groups.insert(Arc::as_ptr(group))
                    && group
                        .sources
                        .iter()
                        .any(|real| is_directory(real) || missing(real).is_some())
                {
                    flagged_groups.insert(Arc::as_ptr(group));
                }
            }
        }
        crate::perf_mark("plan.tail.inputs.flagged");
        // A node's source inputs that may fail (a missing source or a
        // source directory), in order: its own followed by its shared
        // groups' when one of them is flagged (`SourceInputs::listed_where`),
        // filtered before the deduplication.
        fn failing_sources_of<'a>(
            node: &'a PlannedAction,
            source_inputs: &'a BTreeMap<String, SourceInputs>,
            flagged_groups: &HashSet<*const scheduler::InputGroup>,
            may_fail: &dyn Fn(&Path) -> bool,
        ) -> Vec<&'a Path> {
            match source_inputs.get(&node.action.id) {
                None => Vec::new(),
                Some(sources)
                    if sources
                        .groups
                        .iter()
                        .any(|group| flagged_groups.contains(&Arc::as_ptr(group))) =>
                {
                    sources.listed_where(node, may_fail)
                }
                Some(sources) => sources.own_where(node, may_fail),
            }
        }
        // An input's failure: `missing input file 'L'` (SOURCE_INPUT_MISSING)
        // or the traversal error (SOURCE_INPUT_IO_EXCEPTION).
        enum InputFailure {
            Missing(String),
            InError(String),
        }
        // ActionExecutionFunction.createSourceErrorCodeAndMessage
        // (:1543-1582): `N input file(s) are in error or do not exist`.
        let summary = |failures: &[InputFailure]| {
            let in_error = failures
                .iter()
                .any(|failure| matches!(failure, InputFailure::InError(_)));
            let missing = failures
                .iter()
                .any(|failure| matches!(failure, InputFailure::Missing(_)));
            let kinds = [
                in_error.then_some("are in error"),
                missing.then_some("do not exist"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" or ");
            format!("{} input file(s) {kinds}", failures.len())
        };
        let failure_text = |failure: &InputFailure| match failure {
            InputFailure::Missing(label) => format!("missing input file '{label}'"),
            InputFailure::InError(message) => message.clone(),
        };
        let mut errors = Vec::new();
        // Requested targets and their runfiles: `LOC: TARGET: missing input
        // file 'L'` / `LOC: TARGET: error traversing directory ...` lines,
        // then `LOC: N input file(s) ...` (CompletionFunction).
        // An executable's runfiles reach the build through its runfiles
        // tree (RunfilesSupport: the hidden group holds the tree artifact,
        // whose SymlinkTreeAction has them as inputs), so a source
        // directory among them fails that action, not the target.
        // By owner index (one per key, KeyTable).
        // (A mask, in owner order: `hidden` has millions of entries.)
        let mut hidden_owners = vec![false; owners.keys.len()];
        for (owner, _) in &hidden {
            hidden_owners[*owner] = true;
        }
        let mut tree_runfiles = vec![false; owners.keys.len()];
        for owner in (0..owners.keys.len()).filter(|owner| hidden_owners[*owner]) {
            let key = &owners.keys[owner];
            let actual = forwarded.get(key).unwrap_or(&key.label);
            let key = self.configurations.top_key(actual.clone());
            tree_runfiles[owner] =
                runfiles_nodes.contains_key(self.rule_delegations.get(&key).unwrap_or(&key));
        }
        let mut by_target: Vec<(Label, Vec<InputFailure>)> = Vec::new();
        let targets = requested
            .iter()
            .map(|(key, artifact)| ((key, artifact), None))
            .chain(
                hidden
                    .iter()
                    .map(|(owner, artifact)| ((&owners.keys[*owner], artifact), Some(*owner))),
            );
        for ((key, artifact), runfile) in targets {
            if artifact.producer.is_some() {
                continue;
            }
            let failure = match missing(&artifact.real) {
                Some(missing_label) => InputFailure::Missing(missing_label),
                None if runfile.is_some_and(|owner| tree_runfiles[owner]) => continue,
                None => match traversal_error(&artifact.real) {
                    Some(message) => InputFailure::InError(message),
                    None => continue,
                },
            };
            match by_target.iter_mut().find(|(seen, _)| *seen == key.label) {
                Some((_, failures)) => failures.push(failure),
                None => by_target.push((key.label.clone(), vec![failure])),
            }
        }
        for (label, failures) in &by_target {
            let location = match self.target(label) {
                Ok(Target::Rule(rule) | Target::Output(rule, _)) => rule.location.clone(),
                _ => None,
            };
            let shown = crate::rule_declarations::canonical_form(label);
            for failure in failures {
                errors.push(located(
                    location.as_deref(),
                    format!("{shown}: {}", failure_text(failure)),
                ));
            }
            errors.push(located(location.as_deref(), summary(failures)));
        }
        // Actions: `LOC: PROGRESS failed: missing input file 'L'` (or the
        // traversal error) lines, then `LOC: PROGRESS failed: N input
        // file(s) ...`. The genrule progress message is `Executing genrule
        // L` (rules/genrule/GenRuleBase.java); custom actions use their
        // action id.
        // (Built at the first failing action: rare.)
        let mut rules_by_label: Option<BTreeMap<String, &Arc<Rule>>> = None;
        // The actions whose inputs fail (--keep_going: they fail, and
        // what depends on them is not built).
        let mut missing_nodes: Vec<String> = Vec::new();
        // Only a path that names a missing source or a source directory can
        // fail: a node none of whose source paths does is skipped before
        // its paths are listed (deduplicated) for the reports.
        let may_fail = |real: &Path| {
            may_name_either.may_contain(real)
                && (missing_lookup.contains_key(&crate::path_key::PathKey(real))
                    || directory_lookup.contains(&crate::path_key::PathKey(real)))
        };
        let none_may_fail = missing_lookup.is_empty() && directory_lookup.is_empty();
        let failing_paths_of =
            |node| failing_sources_of(node, &source_inputs, &flagged_groups, &may_fail);
        // The nodes that may fail, found on workers (plan B4).
        let candidates = if none_may_fail {
            Vec::new()
        } else {
            let flagged: crate::fast_hash::FxHashSet<usize> =
                flagged_groups.iter().map(|group| *group as usize).collect();
            positions_where(&nodes, self.loading_phase_threads, |node| {
                let flagged = |group: &Arc<scheduler::InputGroup>| {
                    flagged.contains(&(Arc::as_ptr(group) as usize))
                };
                source_inputs
                    .get(&node.action.id)
                    .is_some_and(|sources| sources.any_listed(node, &flagged, &may_fail))
            })
        };
        crate::perf_mark("plan.tail.inputs.candidates");
        for node in candidates.into_iter().map(|position| &nodes[position]) {
            // SourceManifestAction has no inputs (SourceManifestAction.java:
            // 168): its source directories are never traversed.
            let paths_only = matches!(
                node.action.extra.transform,
                Some(crate::action::Transform::RunfilesManifest { .. })
            );
            // Only a path that may fail can (`may_fail`): the listing is
            // filtered before its deduplication (the same paths, in order).
            let failures = failing_paths_of(node)
                .into_iter()
                .filter_map(|real| match missing(real) {
                    Some(label) => Some(InputFailure::Missing(label)),
                    None if paths_only => None,
                    None => traversal_error(real).map(InputFailure::InError),
                })
                .collect::<Vec<_>>();
            if failures.is_empty() {
                continue;
            }
            missing_nodes.push(node.action.id.clone());
            let owner = node.action.id.split('#').next().unwrap_or_default();
            let rule = rules_by_label
                .get_or_insert_with(|| {
                    plan.iter()
                        .map(|(key, rule)| (key.action_owner(top), rule))
                        .collect()
                })
                .get(owner)
                .copied();
            let progress = match rule {
                Some(rule) if matches!(rule.kind, RuleKind::Genrule) => format!(
                    "Executing genrule {}",
                    crate::rule_declarations::canonical_form(&rule.label)
                ),
                _ => node.action.id.clone(),
            };
            let location = rule.and_then(|rule| rule.location.as_deref());
            for failure in &failures {
                errors.push(located(
                    location,
                    format!("{progress} failed: {}", failure_text(failure)),
                ));
            }
            errors.push(located(
                location,
                format!("{progress} failed: {}", summary(&failures)),
            ));
        }
        crate::perf_mark("plan.tail.inputs_checked");
        // Without an execution phase (`--nobuild`) no input is ever read:
        // Bazel reports none missing (genuine 9.3.1 `build --nobuild` of a
        // genrule with a missing source succeeds, tests/fixtures/fatal_console).
        if !self.execute_build {
            errors.clear();
            missing_nodes.clear();
            by_target.clear();
        }
        if !errors.is_empty() {
            errors.splice(0..0, events);
        }
        // --keep_going: the input failures are execution failures of the
        // actions and targets they name (ArtifactFunction /
        // ActionExecutionFunction errors under keepGoing): those actions and
        // every action above them do not run, the targets they name are not
        // built, everything else is.
        self.source_directories_checked = check_directories && !unchecked.get();
        let mut input_unbuilt: Vec<Label> = Vec::new();
        let input_errors = if self.keep_going && !errors.is_empty() {
            let mut failed: HashSet<String> =
                std::mem::take(&mut missing_nodes).into_iter().collect();
            loop {
                let before = failed.len();
                for node in nodes.iter() {
                    if !failed.contains(&node.action.id)
                        && node
                            .all_dependencies()
                            .any(|dependency| failed.contains(dependency.action_id.as_str()))
                    {
                        failed.insert(node.action.id.clone());
                    }
                }
                if failed.len() == before {
                    break;
                }
            }
            nodes.retain(|node| !failed.contains(&node.action.id));
            input_unbuilt = by_target.iter().map(|(label, _)| label.clone()).collect();
            std::mem::take(&mut errors)
        } else {
            Vec::new()
        };
        if !errors.is_empty() {
            // An execution failure of the actions they name, found here
            // (crate::failure_console: the CLI reports it like Bazel's
            // failed action), of the requested targets that need them: the
            // failing actions and every action above them (a reverse
            // worklist), then the requested targets whose requested, hidden
            // or aspect artifacts they produce (once each: an owner mask, a
            // set; the keep-going path's artifacts).
            let mut failed: crate::fast_hash::FxHashSet<&str> =
                missing_nodes.iter().map(String::as_str).collect();
            if !failed.is_empty() {
                let mut index: crate::fast_hash::FxHashMap<&str, Vec<usize>> =
                    crate::fast_hash::FxHashMap::default();
                for (position, node) in nodes.iter().enumerate() {
                    for dependency in node.all_dependencies() {
                        index
                            .entry(dependency.action_id.as_str())
                            .or_default()
                            .push(position);
                    }
                }
                let mut queue: Vec<&str> = failed.iter().copied().collect();
                while let Some(id) = queue.pop() {
                    for position in index.get(id).into_iter().flatten() {
                        let dependent = nodes[*position].action.id.as_str();
                        if failed.insert(dependent) {
                            queue.push(dependent);
                        }
                    }
                }
            }
            let mut failed_labels: Vec<Label> =
                by_target.iter().map(|(label, _)| label.clone()).collect();
            if !failed.is_empty() {
                let produced_failed = |artifact: &Artifact| {
                    artifact
                        .producer
                        .as_ref()
                        .is_some_and(|(id, _)| failed.contains(id.as_str()))
                };
                let mut seen: crate::fast_hash::FxHashSet<&Label> = failed_labels.iter().collect();
                let mut found: Vec<&Label> = Vec::new();
                for (key, artifact) in &requested {
                    if produced_failed(artifact) && seen.insert(&key.label) {
                        found.push(&key.label);
                    }
                }
                let mut owner_failed = vec![false; owners.keys.len()];
                for (owner, artifact) in &hidden {
                    if !owner_failed[*owner] && produced_failed(artifact) {
                        owner_failed[*owner] = true;
                        if seen.insert(&owners.keys[*owner].label) {
                            found.push(&owners.keys[*owner].label);
                        }
                    }
                }
                for (_, label, artifacts) in &aspect_reports {
                    if artifacts.iter().any(produced_failed) && seen.insert(label) {
                        found.push(label);
                    }
                }
                failed_labels.extend(found.into_iter().cloned());
            }
            self.input_failure = Some(failed_labels);
            return Err(errors.join("\n"));
        }
        // --keep_going (docs/KEEP_GOING.md): what each analyzed requested
        // target's completion builds (its requested, hidden and aspect
        // artifacts' producers, the workspace status apart), so execution
        // knows which top-level targets a failed action fails.
        if self.keep_going {
            // In label order, each one's ids sorted once (a map per label
            // was ~0.5 s on ~/code's 6M top-level artifacts).
            let mut order: Vec<&Label> = labels.iter().collect();
            order.sort_unstable();
            order.dedup();
            let slots: crate::fast_hash::FxHashMap<&Label, usize> = order
                .iter()
                .enumerate()
                .map(|(slot, label)| (*label, slot))
                .collect();
            let mut ids_of: Vec<Vec<&str>> = vec![Vec::new(); order.len()];
            let artifacts = requested
                .iter()
                .map(|(key, artifact)| (&key.label, artifact))
                .chain(
                    hidden
                        .iter()
                        .map(|(owner, artifact)| (&owners.keys[*owner].label, artifact)),
                )
                .chain(aspect_reports.iter().flat_map(|(_, label, artifacts)| {
                    artifacts.iter().map(move |artifact| (label, artifact))
                }));
            for (label, artifact) in artifacts {
                if let Some((id, _)) = &artifact.producer
                    && !id.starts_with(crate::request::STATUS_ID_PREFIX)
                    && let Some(slot) = slots.get(label)
                {
                    ids_of[*slot].push(id);
                }
            }
            // (A plan that skipped what failed to analyze is saved like a
            // complete one: the analysis evaluated every target, the
            // failures included, and the plan carries what reporting reads
            // of them; docs/ANALYSIS_SNAPSHOT.md "Failed builds".)
            let errors = self.keep_going_state.take_errors();
            let failed: Vec<(Label, bool)> =
                std::mem::take(&mut failed_labels).into_iter().collect();
            let root_causes = crate::bep::take_keep_going_root_causes(&failed);
            self.keep_going_plan = Some(crate::request::KeepGoingPlan {
                incompatible: self.incompatible_errors.clone(),
                top_level: all_labels.len(),
                errors,
                input_errors,
                unbuilt: input_unbuilt,
                root_causes,
                failed,
                targets: order
                    .into_iter()
                    .zip(ids_of)
                    .map(|(label, mut ids)| {
                        ids.sort_unstable();
                        ids.dedup();
                        (label.clone(), ids.into_iter().map(str::to_owned).collect())
                    })
                    .collect(),
            });
        }
        crate::perf_mark("plan.tail.end");
        self.bep_groups = bep_groups;
        let built = (nodes.into_vec(), requested, aspect_reports, results);
        if self.skip_teardown && !self.execute_build {
            // W7: the process exits right after this --nobuild command
            // (`set_skip_teardown`); the analysis and planning maps are
            // left to the OS instead of being torn down one node at a
            // time. An executing build drops them before execution.
            std::mem::forget((
                plan,
                configured,
                forwarded,
                top_level_aspects,
                (dry, runfiles_info, artifact_index, declared, source_inputs),
                (runfiles_nodes, custom_providers, validation, producers),
                (
                    client_environment,
                    status_client_environment,
                    workspace_status,
                ),
                (
                    provider_keys,
                    delegations,
                    native_output_groups,
                    repositories,
                ),
                (
                    aspect_providers,
                    aspect_target_identities,
                    target_identities,
                    views,
                    input_groups,
                ),
            ));
        }
        Ok(root_checkpoint::Outcome::Continue(built))
    }
}

/// The runfiles providers a dependent sees: file targets have a
/// SingleExecutableFilesToRunProvider and no RunfilesProvider
/// (analysis/configuredtargets/FileConfiguredTarget.java:85-101). A rule's
/// analyzed providers are shared when they carry their FilesToRunProvider
/// (`with_files_to_run` then keeps them as they are).
fn dependency_runfiles(
    target: &Target,
    files: &[File],
    analyzed: Option<&Arc<crate::runfiles::TargetRunfiles>>,
) -> Arc<crate::runfiles::TargetRunfiles> {
    match target {
        Target::Source(_) | Target::Output(..) => Arc::new(
            files
                .first()
                .cloned()
                .map(crate::runfiles::TargetRunfiles::file)
                .unwrap_or_default(),
        ),
        Target::Rule(_) => match analyzed {
            Some(analyzed) if analyzed.files_to_run.is_some() => Arc::clone(analyzed),
            analyzed => Arc::new(
                analyzed
                    .map(|analyzed| crate::runfiles::TargetRunfiles::clone(analyzed))
                    .unwrap_or_default()
                    .with_files_to_run(files),
            ),
        },
    }
}

/// [`Engine::flush_delegations`] of the delegations `recorded` so far
/// (Engine::rule_delegations).
fn flush_recorded_delegations(
    recorded: &BTreeMap<ConfiguredTargetKey, ConfiguredTargetKey>,
    state: &mut ActionPlanning,
) {
    // After a scan every delegation is planned (in `dry`) or pending,
    // and stays so (`dry` only grows; a pending one moves to it): only
    // a new delegation (the map grew) needs another scan. A delegation
    // re-recorded for a requested key is skipped by the scan either way.
    let pending = state.delegations.len();
    if state.delegations_scanned != recorded.len() {
        for (requested, owner) in recorded.iter() {
            if !state.dry.contains_key(requested)
                && !state.delegations.iter().any(|(seen, _)| seen == requested)
            {
                state.delegations.push((requested.clone(), owner.clone()));
            }
        }
        state.delegations_scanned = recorded.len();
    }
    // A pass flushes the delegations whose owner is in `dry` when it
    // visits them. After one, each pending owner was absent and is
    // watched; `dry` only grows, by inserts (the pass's own count): until
    // a watched owner is inserted or a delegation is added, another pass
    // would flush nothing (the walk's cursor flushes at every entry).
    let added = state.delegations.len() != pending;
    let arrived = state.dry.take_arrived();
    if !added && !arrived {
        debug_assert!(
            state
                .delegations
                .iter()
                .all(|(_, owner)| !state.dry.contains_key(owner)),
            "a pending delegation's owner arrived unwatched"
        );
        return;
    }
    state
        .dry
        .watch_only(state.delegations.iter().map(|(_, owner)| owner));
    let before = state.delegations.len();
    flush_delegations(
        &mut state.delegations,
        &mut state.delegated_keys,
        &mut state.dry,
        &mut state.custom_providers,
        &mut state.provider_keys,
        &mut state.runfiles_info,
    );
    if state.delegations.len() != before {
        // (What the pass inserted for a remaining owner stays noted.)
        state
            .dry
            .watch_only(state.delegations.iter().map(|(_, owner)| owner));
    }
}

/// Copy the files and providers of each delegate key planned so far to the
/// requested key that delegates to it (a rule transition's key).
fn flush_delegations(
    delegations: &mut Vec<(ConfiguredTargetKey, ConfiguredTargetKey)>,
    delegated_keys: &mut Vec<ConfiguredTargetKey>,
    dry: &mut DryMap,
    custom_providers: &mut KeyMap<BTreeMap<String, starlark::values::OwnedFrozenValue>>,
    provider_keys: &mut KeyMap<Vec<String>>,
    runfiles_info: &mut KeyMap<Arc<crate::runfiles::TargetRunfiles>>,
) {
    delegations.retain(|(requested, owner)| {
        let Some(files) = dry.get(owner).cloned() else {
            return true;
        };
        dry.insert(requested.clone(), files);
        delegated_keys.push(requested.clone());
        if let Some(providers) = custom_providers.get(owner).cloned() {
            custom_providers.insert(requested.clone(), providers);
        }
        if let Some(keys) = provider_keys.get(owner).cloned() {
            provider_keys.insert(requested.clone(), keys);
        }
        // N23a's RunfilesProvider/FilesToRunProvider follow the delegate too.
        if let Some(runfiles) = runfiles_info.get(owner).cloned() {
            runfiles_info.insert(requested.clone(), runfiles);
        }
        false
    });
}

/// `BAZEL_RS_SNAPSHOT_INDEX_DUMP=<file>` (hidden, tests): write the
/// incremental-analysis index of the planned build, its timing-only costs
/// cleared, so two analyses' indexes can be compared.
fn debug_dump_index(index: Option<&crate::snapshot::incremental::Index>) {
    // snapshot-unrecorded: a hidden diagnostics dump of the index being saved; it changes nothing the analysis computes.
    let Some(path) = std::env::var_os("BAZEL_RS_SNAPSHOT_INDEX_DUMP") else {
        return;
    };
    let Some(index) = index else {
        return;
    };
    let mut index = index.clone();
    index.costs.clear();
    // snapshot-unrecorded: writes the diagnostics dump requested above.
    let _ = std::fs::write(path, format!("{index:#?}\n"));
}

/// Marks an error that aborts the analysis of a requested target; the
/// build prefixes `Analysis of target 'L' failed; build aborted: `.
const ANALYSIS_ABORTED: &str = "\u{0}analysis aborted:";

/// `No repository visible as '@R' from main repository` (or `from repository
/// '@@C'`) for a label text naming an apparent repository the context
/// repository does not see (RepositoryFetchFunction.java:149-153,
/// cmdline/RepositoryName.java:251-258).
fn unknown_apparent_repository(text: &str, context: &str, error: &str) -> Option<String> {
    if !error.starts_with("unknown apparent repository") {
        return None;
    }
    let name = text
        .strip_prefix('@')
        .filter(|rest| !rest.starts_with('@'))
        .and_then(|rest| rest.split_once("//"))
        .map(|(name, _)| name)?;
    Some(format!(
        "No repository visible as '@{name}' from {}",
        if context.is_empty() {
            "main repository".to_owned()
        } else {
            format!("repository '@@{context}'")
        }
    ))
}

/// The RecursivePkgFunction order of packages below a directory: sorted
/// directory entries, a directory's subpackages before the directory itself
/// (a STABLE_ORDER nested set iterates postorder).
fn subpackages_first(a: &str, b: &str) -> std::cmp::Ordering {
    let mut left = a.split('/').filter(|part| !part.is_empty());
    let mut right = b.split('/').filter(|part| !part.is_empty());
    loop {
        match (left.next(), right.next()) {
            (Some(x), Some(y)) if x == y => continue,
            (Some(x), Some(y)) => return crate::native_rules::java_string_cmp(x, y),
            // A descendant comes before its ancestor.
            (Some(_), None) => return std::cmp::Ordering::Less,
            (None, Some(_)) => return std::cmp::Ordering::Greater,
            (None, None) => return std::cmp::Ordering::Equal,
        }
    }
}

/// TargetSuggester.suggestTargets (packages/TargetSuggester.java:41-140) with
/// SpellChecker.editDistance (net/starlark/java/spelling/SpellChecker.java:33-77).
fn suggest_targets(input: &str, words: &BTreeSet<String>) -> String {
    let lower = input.to_lowercase();
    let max = 5.min(input.encode_utf16().count().div_ceil(2));
    let mut by_distance: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
    for word in words {
        let candidate = word.to_lowercase();
        if let Some(distance) = starlark::errors::bazel_edit_distance(&lower, &candidate, max) {
            by_distance.entry(distance).or_default().push(word);
        }
    }
    let suggested = if let Some(words) = by_distance.get(&0).or_else(|| by_distance.get(&1)) {
        words.iter().take(10).copied().collect::<Vec<_>>()
    } else {
        let mut suggested = Vec::new();
        for distance in 2..max {
            for word in by_distance.get(&distance).into_iter().flatten() {
                if suggested.len() < 10 {
                    suggested.push(*word);
                }
            }
        }
        suggested
    };
    match suggested.as_slice() {
        [] => String::new(),
        [only] => format!(" (did you mean {only}?)"),
        [init @ .., last] => format!(" (did you mean {}, or {last}?)", init.join(", ")),
    }
}

/// CommonPrerequisiteValidator.generateVisibilityConflictMessage
/// (analysis/CommonPrerequisiteValidator.java:380-405, default
/// --noverbose_visibility_errors) reported by RuleContext.ruleError at the
/// consuming rule (`LOC: in CLASS rule L: `, EventHandlingErrorReporter.java:80-82).
/// `description` is describeTargetWithAliases(WITHOUT_KIND); `is_source`
/// whether the (alias chain's end) target is a source file. Implicit
/// (private Starlark) attributes are attributed to the consumer target here,
/// not to its rule's `.bzl` (divergence, docs/CONFIGURATION.md).
/// `owner` is the defining `.bzl` of an implicit dependency's rule class
/// (CommonPrerequisiteValidator.generateVisibilityConflictMessage,
/// analysis/CommonPrerequisiteValidator.java:376-397: `consumerOrOwnerLocation`).
fn visibility_error(
    rule: &Rule,
    description: &str,
    is_source: bool,
    owner: Option<&Label>,
) -> String {
    located(
        rule.location.as_deref(),
        visibility_message(rule, description, is_source, owner),
    )
}

fn visibility_message(
    rule: &Rule,
    description: &str,
    is_source: bool,
    owner: Option<&Label>,
) -> String {
    let mut message = format!(
        "in {} rule {}: Visibility error:\n{description} is not visible from\ntarget '{}'\nRecommendation: modify the visibility declaration if you think the dependency is legitimate. For more info see https://bazel.build/concepts/visibility",
        rule.rule_class_name(),
        crate::rule_declarations::canonical_form(&rule.label),
        crate::rule_declarations::canonical_form(owner.unwrap_or(&rule.label)),
    );
    if is_source {
        message.push_str(
            ". To set the visibility of that source file target, use the exports_files() function",
        );
    }
    message
}

/// TargetUtils.formatMissingEdge (packages/TargetUtils.java:394-430) at the
/// consuming rule's location (MissingEdgeError, analysis/producers/MissingEdgeError.java:86-111;
/// DependencyProducer.java:279-290): an explicit dependency appends
/// ` and referenced by 'L'`; an implicit one (label_flag/label_setting's
/// late-bound `:alias`, private Starlark attributes) is `every rule of type
/// KIND implicitly depends upon the target 'D', but this target could not be
/// found because of: MESSAGE`. A missing package is first reported on its
/// own (the package lookup error event). Other errors pass through.
fn missing_edge(rule: &Rule, dependency: &Label, error: String) -> String {
    let package = error.starts_with("no such package '");
    if !package && !error.starts_with("no such target '") {
        return error;
    }
    let explicit = match (&rule.kind, &rule.custom) {
        (RuleKind::Native("label_flag" | "label_setting"), _) => false,
        (_, Some(custom)) => custom.attrs.iter().any(|(name, value)| {
            !name.starts_with('_')
                && crate::package::custom_dependency_labels(&BTreeMap::from([(
                    name.clone(),
                    value.clone(),
                )]))
                .iter()
                .any(|text| Label::parse_canonical(text).as_ref() == Ok(dependency))
        }),
        _ => true,
    };
    let edge = if explicit {
        format!(
            "{error} and referenced by '{}'",
            crate::rule_declarations::canonical_form(&rule.label)
        )
    } else {
        format!(
            "every rule of type {} implicitly depends upon the target '{}', but this target could not be found because of: {error}",
            rule.rule_class_name(),
            crate::rule_declarations::canonical_form(dependency)
        )
    };
    let edge = located(rule.location.as_deref(), edge);
    if package {
        format!("{error}\n{edge}")
    } else {
        edge
    }
}

/// [`located`] for each line of several events.
fn located_lines(location: Option<&str>, messages: &str) -> String {
    messages
        .lines()
        .map(|message| located(location, message.to_owned()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Event text with Bazel's `LOCATION: ` prefix when the location is known.
/// ToolchainTypeRequirements of canonical `(label, mandatory)` pairs
/// (crate::toolchains::parse_label keeps deferred unknown repositories).
fn requirements(types: &[(String, bool)]) -> Result<Vec<ToolchainTypeRequirement>, String> {
    types
        .iter()
        .map(|(text, mandatory)| {
            Ok(ToolchainTypeRequirement {
                label: crate::toolchains::parse_label(text)?,
                mandatory: *mandatory,
                ignore_if_invalid: false,
            })
        })
        .collect()
}

fn located(location: Option<&str>, message: String) -> String {
    match location {
        Some(location) => format!("{location}: {message}"),
        None => message,
    }
}

/// A pattern's failure to load the package it names
/// (BuildFileContainsErrorsException): a BUILD file whose loads fail is
/// `error loading package 'P': MESSAGE` (genuine 9.3.1 captures
/// tests/fixtures/fatal_console, keep_going, package_errors). Main
/// repository packages named by a single target or `:all` pattern; other
/// messages unchanged.
fn package_error_message(pattern: &crate::target_pattern::Pattern, message: String) -> String {
    use crate::target_pattern::Kind;
    // A BUILD file that does not compile (B107, crate::bazel_syntax): its
    // package has errors and no targets. A target of it is `no such
    // target` (NoSuchTargetException); a wildcard over it reports the
    // package's errors (RecursiveDirectoryTraversalFunction's `package
    // contains errors: PKG`, Package's `package contains errors: PKG:
    // MESSAGE`) and fails with BuildFileContainsErrorsException (genuine
    // capture tests/fixtures/syntax_errors).
    // (The package the pattern names, else one of the pattern's
    // repository: a BUILD file can be two repositories' packages.)
    let report = crate::bazel_syntax::build_report(&message, |package| match &pattern.kind {
        Kind::SingleTarget { .. } | Kind::TargetsInPackage { .. } if pattern.repo.is_none() => {
            package == pattern.package
        }
        _ => {
            package.starts_with("@@")
                == pattern.repo.as_deref().is_some_and(|repo| !repo.is_empty())
        }
    });
    if let Some(report) = report {
        return match &pattern.kind {
            Kind::SingleTarget { target } => format!(
                "{message}\nno such target '{}': target '{target}' not declared in package '{}' defined by {}",
                crate::bazel_syntax::package_label(&report.package, target),
                report.package,
                report.build_file
            ),
            Kind::PathAsTarget { .. } => message,
            kind => {
                let recursive = matches!(kind, Kind::TargetsBelowDirectory { .. });
                let mut text = message;
                if recursive {
                    text.push_str(&format!("\npackage contains errors: {}", report.package));
                }
                text.push_str(&format!(
                    "\npackage contains errors: {}: {}\nError evaluating '{}': error loading package '{}': Package '{}' contains errors",
                    report.package, report.first_message, pattern.original, report.package, report.package
                ));
                text
            }
        };
    }
    let names_package = matches!(
        pattern.kind,
        Kind::SingleTarget { .. } | Kind::TargetsInPackage { .. }
    );
    if names_package && pattern.repo.is_none() && message.starts_with("cannot load '") {
        format!("error loading package '{}': {message}", pattern.package)
    } else {
        message
    }
}

/// Package `id`'s load failure as BuildFileContainsErrorsException words a
/// failed `load()`: `error loading package 'P': cannot load …` (genuine
/// tests/fixtures/package_errors, fatal_console); other errors unchanged.
pub(crate) fn load_failure(id: &PackageId, error: String) -> String {
    let events = crate::failure_console::events(&error);
    let last = crate::failure_console::printed(events.last().expect("an error has an event"));
    // (The explicit-module profile's absent @@bazel_tools is the command's
    // configuration, not the package's: it stays a failure of the command,
    // exit 1, nothing written; tests/eager_resolution_mapping.rs.)
    if !last.starts_with("cannot load '")
        || last.ends_with(crate::repository::BAZEL_TOOLS_UNAVAILABLE)
    {
        return error;
    }
    let display = if id.repository.is_empty() {
        id.package.to_string()
    } else {
        format!("@@{}//{}", id.repository, id.package)
    };
    let start: usize = events[..events.len() - 1]
        .iter()
        .map(|event| event.len() + 1)
        .sum();
    format!(
        "{}error loading package '{display}': {}",
        &error[..start],
        &error[start..]
    )
}

/// A package of the wildcard over `directory` that failed to load (not one
/// with errors): RecursivePackageProviderBackedTargetPatternResolver's
/// `error loading package under directory 'DIRECTORY': ` (the pattern's
/// directory, :227) before the pattern's own message (B110, genuine
/// tests/fixtures/syntax_errors and package_errors: a `.bzl` file that does
/// not compile, a load of a missing one).
fn under_directory(error: String, directory: &str) -> String {
    if crate::bazel_syntax::build_report(&error, |_| true).is_some() {
        return error;
    }
    let events = crate::failure_console::events(&error);
    let last = crate::failure_console::printed(events.last().expect("an error has an event"));
    if !last.starts_with("error loading package '") {
        return error;
    }
    let start: usize = events[..events.len() - 1]
        .iter()
        .map(|event| event.len() + 1)
        .sum();
    format!(
        "{}error loading package under directory '{directory}': {}",
        &error[..start],
        &error[start..]
    )
}

/// TargetPatternResolverUtil.getParsingErrorMessage's `while parsing
/// 'PATTERN': ` on the pattern's own message, the package's events before
/// it untouched (B110: a loaded `.bzl` file's syntax errors, then `while
/// parsing '//p:all': error loading package 'p': compilation of module …
/// failed`). A BUILD file that does not compile is no parsing message:
/// its package has errors ([`package_error_message`]'s `Error evaluating
/// '…'`, genuine captures tests/fixtures/syntax_errors).
fn while_parsing(original: &str, error: String, id: &PackageId) -> String {
    let display = if id.repository.is_empty() {
        id.package.to_string()
    } else {
        format!("@@{}//{}", id.repository, id.package)
    };
    if crate::bazel_syntax::build_report(&error, |package| package == display).is_some() {
        return error;
    }
    // (The events are the error's lines split at each event's start, the
    // newlines between them left out.)
    let events = crate::failure_console::events(&error);
    let start: usize = events[..events.len() - 1]
        .iter()
        .map(|event| event.len() + 1)
        .sum();
    format!(
        "{}while parsing '{original}': {}",
        &error[..start],
        &error[start..]
    )
}

/// `error` of `rule`'s configured target in `config` with
/// ConfiguredTargetFunction's `LOC: Analysis of target 'L' (config: C)
/// failed` event after its own rule errors
/// (crate::failure_console::with_configured_failure; the short id of the
/// native configuration, like the toolchain resolution's `(C)`). The
/// engine's retry signals pass unchanged (none is a rule error).
pub(crate) fn configured_failure(error: String, rule: &Rule, config: ConfigId) -> String {
    // An evaluator payload renders later (a cycle, which genuine reports
    // without the event, or a registration report).
    if eval::linearize::chains::has_payload(&error) {
        return error;
    }
    let id = config.to_string();
    crate::failure_console::with_configured_failure(
        error,
        &crate::rule_declarations::canonical_form(&rule.label),
        rule.location.as_deref(),
        &id[..id.len().min(7)],
    )
}

/// A genrule with `executable = True` (a nonconfigurable boolean).
fn genrule_is_executable(rule: &Rule) -> bool {
    matches!(rule.kind, RuleKind::Genrule)
        && rule.native.as_deref().is_some_and(|native| {
            matches!(
                native.attrs.get("executable"),
                Some(crate::custom_rule::AttrValue::Bool(true))
            )
        })
}

/// GenRuleBase.create (rules/genrule/GenRuleBase.java:78-86): an executable
/// genrule with several outputs is an attribute error; the missing-`cmd`
/// error (:262-284) is reported with it.
fn genrule_executable_error(rule: &Rule, outputs: usize) -> Option<String> {
    if !genrule_is_executable(rule) || outputs <= 1 {
        return None;
    }
    let shown = crate::rule_declarations::canonical_form(&rule.label);
    let mut errors = format!(
        "in executable attribute of genrule rule {shown}: if genrules produce executables, they are allowed only one output. If you need the executable=1 argument, then you should split this genrule into genrules producing single outputs"
    );
    if rule.cmd.is_none() {
        errors.push_str(&format!(
            "\nin cmd attribute of genrule rule {shown}: missing value for `cmd` attribute, you can also set `cmd_ps` or `cmd_bat` on Windows and `cmd_bash` on other platforms."
        ));
    }
    Some(located_lines(rule.location.as_deref(), &errors))
}

/// RuleContextConstraintSemantics.validateAttributes
/// (analysis/constraints/RuleContextConstraintSemantics.java:354-367), run by
/// RuleConfiguredTargetBuilder.build after the rule's factory or
/// implementation (analysis/RuleConfiguredTargetBuilder.java:104-106,
/// 450-468): an explicit empty `restricted_to` is an attribute error.
fn restricted_to_error(rule: &Rule) -> Result<(), String> {
    let explicit_empty = |target: &crate::native_rules::NativeTarget| matches!(target.attrs.get("restricted_to"), Some(crate::custom_rule::AttrValue::Labels(labels)) if labels.is_empty());
    let empty = rule.native.as_deref().is_some_and(explicit_empty)
        || rule
            .custom
            .as_ref()
            .is_some_and(|custom| explicit_empty(&custom.declaration.builtin.target));
    if empty {
        return Err(located(
            rule.location.as_deref(),
            format!(
                "in restricted_to attribute of {} rule {}: attribute cannot be empty",
                rule.rule_class_name(),
                crate::rule_declarations::canonical_form(&rule.label)
            ),
        ));
    }
    Ok(())
}

fn rule_authority(rule: &Rule) -> PackageId {
    rule.macro_owner
        .as_ref()
        .map(|owner| owner.definition_package.clone())
        .unwrap_or_else(|| rule.label.package_id())
}

/// CommonPrerequisiteValidator.isVisibleToConsumer (:244-288): the location
/// `dependency` (as written, an alias not followed) must be visible to from
/// `rule`. A symbolic macro that was given the label by its caller
/// delegates the check to its caller (recursively); otherwise the declaring
/// macro's definition package, or the rule's own package at top level.
fn consumer_location(rule: &Rule, dependency: &Label) -> PackageId {
    let mut owner = rule.macro_owner.as_ref();
    while let Some(macro_owner) = owner {
        if !macro_owner.attribute_labels.contains(dependency) {
            return macro_owner.definition_package.clone();
        }
        owner = macro_owner.parent.as_deref();
    }
    rule.label.package_id()
}

/// The second location of [`consumer_location`]'s check
/// (CommonPrerequisiteValidator.isVisibleToConsumer, :278-284): when the
/// macro whose declaration decides is a rule finalizer, the package of its
/// BUILD file, whose privileges a finalizer also has.
fn finalizer_location(rule: &Rule, dependency: &Label) -> Option<PackageId> {
    let mut owner = rule.macro_owner.as_ref();
    while let Some(macro_owner) = owner {
        if !macro_owner.attribute_labels.contains(dependency) {
            return macro_owner.finalizer.then(|| rule.label.package_id());
        }
        owner = macro_owner.parent.as_deref();
    }
    None
}

fn check_macro_namespace(rule: &Rule, target: &Label) -> Result<(), String> {
    if let Some(owner) = &rule.macro_owner {
        let valid = target.name == owner.name
            || target
                .name
                .strip_prefix(&owner.name)
                .is_some_and(|suffix| suffix.len() > 1 && suffix.starts_with(['_', '-', '.']));
        if !valid {
            // Package.checkMacroNamespaceCompliance (packages/Package.java:319-331).
            return Err(format!(
                "Target {target} declared in symbolic macro '{}' violates macro naming rules and cannot be built. Name must be the same as the macro's name, or the macro's name followed by '_' (recommended), '-', or '.', and a non-empty string.",
                owner.name
            ));
        }
    }
    Ok(())
}

/// The build's producers of output paths, global across configurations
/// (Bazel's action graph: MapBasedActionGraph, ArtifactPrefixConflicts):
/// one shared [`OutputProducer`] per producing action (or native output).
struct Producers {
    /// Output path -> producer (lookups only, never iterated in an order
    /// that is observed), with the plan index that registered it; hashed
    /// by [`parallel::path_hash`].
    paths: hashbrown::HashTable<ProducerEntry>,
    /// Every proper ancestor of a registered output path: a path in it has
    /// a registered path below it (the prefix-conflict check), answered
    /// without an ordered map; with its [`parallel::path_hash`].
    ancestors: hashbrown::HashTable<(u64, PathBuf)>,
    /// The plan index of the target registering now while a pipelined walk
    /// commits (its turn, or its index when it commits ahead of its turn);
    /// `u32::MAX` (unordered) outside one.
    stamp: u32,
    /// The plan index of the target at its turn (`u32::MAX` outside a
    /// pipelined walk): plan B S0's shared-action counter.
    turn: u32,
    /// The hashes of the registered paths and their ancestors, shared with
    /// the analysis workers (S1: a worker whose outputs meet one leaves
    /// the delta to the coordinator); `None` in a delta's own producers.
    hashes: Option<Arc<delta::PathHashes>>,
}

/// One registered output path of [`Producers`].
struct ProducerEntry {
    hash: u64,
    path: PathBuf,
    producer: Arc<OutputProducer>,
    /// The plan index that registered it.
    stamp: u32,
}

/// An output path with the [`parallel::path_hash`] of itself and of each
/// of its proper ancestors (nearest first, the empty path excluded):
/// computed once — on the analysis worker that builds a commit delta — and
/// used by every map a registration updates or checks ([`Producers`],
/// [`delta::PathHashes`]).
#[derive(Clone)]
pub(super) struct HashedPath {
    path: PathBuf,
    hash: u64,
    ancestors: Box<[u64]>,
}

impl HashedPath {
    fn new(path: PathBuf) -> Self {
        let hash = parallel::path_hash(&path);
        let ancestors = proper_ancestors(&path).map(parallel::path_hash).collect();
        Self {
            path,
            hash,
            ancestors,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn hash(&self) -> u64 {
        self.hash
    }

    /// The proper ancestors with their hashes, nearest first.
    fn ancestors(&self) -> impl Iterator<Item = (&Path, u64)> {
        proper_ancestors(&self.path).zip(self.ancestors.iter().copied())
    }
}

/// The proper ancestors of `path` that Producers keeps, nearest first.
fn proper_ancestors(path: &Path) -> impl Iterator<Item = &Path> {
    path.ancestors()
        .skip(1)
        .take_while(|ancestor| !ancestor.as_os_str().is_empty())
}

impl Default for Producers {
    fn default() -> Self {
        Self {
            paths: Default::default(),
            ancestors: Default::default(),
            stamp: u32::MAX,
            turn: u32::MAX,
            hashes: Some(Default::default()),
        }
    }
}

impl Producers {
    /// The registrations from now on are the target's at plan `index`
    /// (`None`: unordered); returns the previous stamp.
    fn set_stamp(&mut self, index: Option<usize>) -> u32 {
        let stamp = index.map_or(u32::MAX, |index| {
            u32::try_from(index).unwrap_or(u32::MAX - 1)
        });
        std::mem::replace(&mut self.stamp, stamp)
    }

    fn restore_stamp(&mut self, stamp: u32) {
        self.stamp = stamp;
    }

    #[cfg(test)]
    fn new() -> Self {
        Self::default()
    }

    fn get_indexed(&self, output: &Path) -> Option<(&Arc<OutputProducer>, u32)> {
        self.get_hashed(parallel::path_hash(output), output)
    }

    /// [`Self::get_indexed`] of `output` hashed as `hash`.
    fn get_hashed(&self, hash: u64, output: &Path) -> Option<(&Arc<OutputProducer>, u32)> {
        self.paths
            .find(hash, |entry| entry.path == output)
            .map(|entry| (&entry.producer, entry.stamp))
    }

    /// Whether `output` (hashed as `hash`) has a registered path below it.
    fn has_below(&self, hash: u64, output: &Path) -> bool {
        self.ancestors
            .find(hash, |(_, ancestor)| ancestor == output)
            .is_some()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.paths.len()
    }

    #[cfg(test)]
    fn values(&self) -> impl Iterator<Item = &Arc<OutputProducer>> {
        self.paths.iter().map(|entry| &entry.producer)
    }

    /// A delta's own producers ([`delta::DeltaBuilder`]), registering as
    /// plan index `stamp`.
    fn local(stamp: u32) -> Self {
        Self {
            stamp,
            hashes: None,
            ..Self::default()
        }
    }

    fn insert(&mut self, output: PathBuf, producer: Arc<OutputProducer>) {
        self.insert_hashed(HashedPath::new(output), producer);
    }

    /// Register `producer` for `output` (replacing a registration of the
    /// path), with the hashes `output` carries: each map hashes nothing,
    /// and an ancestor is allocated only when it is new.
    fn insert_hashed(&mut self, output: HashedPath, producer: Arc<OutputProducer>) {
        if let Some(hashes) = &self.hashes {
            hashes.insert_hashed(output.hash, &output.ancestors);
        }
        for (ancestor, hash) in output.ancestors() {
            match self
                .ancestors
                .entry(hash, |(_, known)| known == ancestor, |(hash, _)| *hash)
            {
                hashbrown::hash_table::Entry::Occupied(_) => break,
                hashbrown::hash_table::Entry::Vacant(entry) => {
                    entry.insert((hash, ancestor.to_path_buf()));
                }
            }
        }
        let HashedPath { path, hash, .. } = output;
        let stamp = self.stamp;
        match self
            .paths
            .entry(hash, |entry| entry.path == path, |entry| entry.hash)
        {
            hashbrown::hash_table::Entry::Occupied(mut entry) => {
                let entry = entry.get_mut();
                entry.producer = producer;
                entry.stamp = stamp;
            }
            hashbrown::hash_table::Entry::Vacant(entry) => {
                entry.insert(ProducerEntry {
                    hash,
                    path,
                    producer,
                    stamp,
                });
            }
        }
    }

    /// Room for `additional` more output paths and ancestors.
    fn reserve(&mut self, additional: usize) {
        self.paths.reserve(additional, |entry| entry.hash);
        self.ancestors.reserve(additional, |(hash, _)| *hash);
    }

    /// The first registered path below `output` in path order (what an
    /// ordered map's range from `output` finds first), if any.
    fn first_below(&self, output: &Path) -> Option<(&PathBuf, &Arc<OutputProducer>, u32)> {
        if !self.has_below(parallel::path_hash(output), output) {
            return None;
        }
        self.paths
            .iter()
            .filter(|entry| entry.path.as_path() != output && entry.path.starts_with(output))
            .min_by(|a, b| a.path.cmp(&b.path))
            .map(|entry| (&entry.path, &entry.producer, entry.stamp))
    }
}

/// The producer of output paths ([`register_output`]).
#[derive(Debug)]
struct OutputProducer {
    /// The owning action-lookup key's display: a configured target key's
    /// label, or `label[config]%aspect` of an aspect application (AspectKey
    /// as ActionLookupKey).
    owner: String,
    /// The owner's label as an action conflict names it
    /// (ActionConflictException's `Label:` line, Label.print), when it is
    /// not `owner` (an aspect application's base target).
    label: Option<String>,
    /// The producing Starlark action's id and owner-independent key
    /// (crate::shared_actions), which Actions.canBeShared may share with an
    /// equal action of another owner; `None` for the native producers
    /// (genrule, runfiles support, workspace status), which are never
    /// shared.
    action: Option<(String, crate::shared_actions::ActionKey)>,
}

impl OutputProducer {
    /// A native producer owned by `owner` (whose label it names).
    fn native(owner: &str) -> Arc<Self> {
        Arc::new(Self {
            owner: owner.to_owned(),
            label: None,
            action: None,
        })
    }

    /// The producer of a registered Starlark action's outputs, owned by
    /// `owner` of `label`.
    fn action(
        owner: &str,
        label: &str,
        registered: &crate::analysis_runtime::RegisteredAction,
    ) -> Arc<Self> {
        Arc::new(Self {
            owner: owner.to_owned(),
            label: (label != owner).then(|| label.to_owned()),
            action: Some((registered.action.id.clone(), registered.key)),
        })
    }

    fn label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.owner)
    }
}

/// Backstop of commits ahead of their turn (plan B review): a path an
/// earlier target in plan order (registering as `stamp`) meets that a later
/// target registered ahead of its turn. The sequential engine would name
/// them the other way round (or give the shared action to the earlier
/// one), so the build stops with the workaround named.
fn out_of_order(
    stamp: u32,
    output: &Path,
    registered: u32,
    previous: &OutputProducer,
) -> Option<String> {
    (stamp != u32::MAX && registered != u32::MAX && registered > stamp).then(|| {
        format!(
            "internal error: output {} was registered by {} ahead of its turn, before a target earlier in plan order met it (BAZEL_RS_NO_COMMIT_AHEAD=1 commits every target at its turn)",
            output.display(),
            previous.label()
        )
    })
}

/// The producers an output registration is checked against
/// ([`check_output`]): the build's ([`Producers`]), or a commit delta's own
/// over them (crate::engine::delta).
trait ProducerLookup {
    /// The producer registered for exactly `output`, with its plan index.
    fn indexed(&self, output: &Path) -> Option<(&Arc<OutputProducer>, u32)>;
    /// The first registered path below `output` in path order.
    fn below(&self, output: &Path) -> Option<(&PathBuf, &Arc<OutputProducer>, u32)>;
    /// The plan index of the target registering now (`u32::MAX`: unordered).
    fn registering(&self) -> u32;
}

impl ProducerLookup for Producers {
    fn indexed(&self, output: &Path) -> Option<(&Arc<OutputProducer>, u32)> {
        self.get_indexed(output)
    }

    fn below(&self, output: &Path) -> Option<(&PathBuf, &Arc<OutputProducer>, u32)> {
        self.first_below(output)
    }

    fn registering(&self) -> u32 {
        self.stamp
    }
}

/// What registering an output decides ([`check_output`]).
enum OutputRegistration {
    /// A new producer of the path.
    New,
    /// The equal action with this id, registered at this plan index,
    /// produces it (a shared action).
    Shared(String, u32),
}

/// What registering `producer` for `output` in `producers` decides
/// ([`register_output`]), without registering it.
fn check_output(
    producers: &impl ProducerLookup,
    output: &Path,
    producer: &Arc<OutputProducer>,
) -> Result<OutputRegistration, String> {
    let stamp = producers.registering();
    if let Some((previous, registered)) = producers.indexed(output) {
        if let Some(error) = out_of_order(stamp, output, registered, previous) {
            return Err(error);
        }
        let path = output.to_string_lossy();
        let (attempted, first) = (producer.label(), previous.label());
        return match (&producer.action, &previous.action) {
            (Some((_, key)), Some((id, earlier))) => match key.sharing_between_owners(earlier) {
                crate::shared_actions::Sharing::Shared => {
                    Ok(OutputRegistration::Shared(id.clone(), registered))
                }
                crate::shared_actions::Sharing::Conflict => Err(
                    crate::shared_actions::conflict_message(&path, attempted, first),
                ),
                crate::shared_actions::Sharing::Unmodelled(reason) => Err(
                    crate::shared_actions::unmodelled_message(&path, attempted, first, reason),
                ),
            },
            _ => Err(crate::shared_actions::conflict_message(
                &path, attempted, first,
            )),
        };
    }
    for ancestor in output.ancestors().skip(1) {
        if let Some((previous, registered)) = producers.indexed(ancestor) {
            if let Some(error) = out_of_order(stamp, ancestor, registered, previous) {
                return Err(error);
            }
            return Err(crate::shared_actions::prefix_conflict_message(
                (&ancestor.to_string_lossy(), previous.label()),
                (&output.to_string_lossy(), producer.label()),
            ));
        }
    }
    if let Some((previous_path, previous, registered)) = producers.below(output) {
        if let Some(error) = out_of_order(stamp, previous_path, registered, previous) {
            return Err(error);
        }
        return Err(crate::shared_actions::prefix_conflict_message(
            (&output.to_string_lossy(), producer.label()),
            (&previous_path.to_string_lossy(), previous.label()),
        ));
    }
    Ok(OutputRegistration::New)
}

/// Whether registering `output` would meet a producer in `producers`: the
/// path itself, an ancestor or a path below it is registered (S1: a delta
/// built without them is built again on the coordinator then).
fn meets_producer(producers: &Producers, output: &Path) -> bool {
    producers.get_indexed(output).is_some()
        || producers.has_below(parallel::path_hash(output), output)
        || output
            .ancestors()
            .skip(1)
            .any(|ancestor| producers.get_indexed(ancestor).is_some())
}

/// [`meets_producer`] of an output path with its hashes.
fn meets_producer_hashed(producers: &Producers, output: &HashedPath) -> bool {
    producers.get_hashed(output.hash, output.path()).is_some()
        || producers.has_below(output.hash, output.path())
        || output
            .ancestors()
            .any(|(ancestor, hash)| producers.get_hashed(hash, ancestor).is_some())
}

/// Register `producer` for `output`. Output paths are global across
/// configurations. An exact path another producer already registered is
/// that producer's action when the two can be shared (Actions.canBeShared
/// between owners, MapBasedActionGraph.registerAction
/// actions/MapBasedActionGraph.java:46-63; crate::shared_actions): the
/// first producer's action id is returned, and the caller plans no node
/// for its own action — its outputs are its own Artifacts produced by the
/// first owner's action, which the first target in commit order owns.
/// Otherwise an exact path is Bazel's action conflict (both owners named),
/// and a path below or above another producer's output is Bazel's prefix
/// conflict (Actions.findArtifactPrefixConflicts, both owners named).
fn register_output(
    producers: &mut Producers,
    output: &Path,
    producer: &Arc<OutputProducer>,
) -> Result<Option<String>, String> {
    parallel::record_registered_output(output);
    let checked = check_output(producers, output, producer);
    if order_audit::enabled() {
        match &checked {
            Ok(OutputRegistration::Shared(id, _)) => order_audit::note_shared(
                output,
                Some(id),
                order_audit::Sharer::Owner(producer.owner.clone()),
            ),
            Err(_) => order_audit::note_conflict(),
            Ok(OutputRegistration::New) => {}
        }
    }
    match checked? {
        OutputRegistration::New => {
            producers.insert(output.to_path_buf(), Arc::clone(producer));
            Ok(None)
        }
        OutputRegistration::Shared(id, registered) => {
            parallel::note_shared(producers.stamp, registered, producers.turn);
            Ok(Some(id))
        }
    }
}

/// The first commit loop of a target's (or aspect application's) Starlark
/// actions: every output registered with its producer ([`register_output`],
/// owner and label `owner`) and indexed as the Artifact of its declared File
/// — produced by the action itself, or, when the action is equal to another
/// owner's producer of its outputs (Actions.canBeShared), by that action:
/// the outputs stay this owner's Artifacts (File.owner is the declaring
/// target, as Bazel keeps each target's own Artifact) and the action plans
/// no node. Returns, per action, whether it is shared. A shared output's
/// `declared` entry (an output-file target's lookup) stays the first
/// owner's unless `predeclared` says it is this owner's output-file target.
fn register_action_outputs(
    actions: &[crate::analysis_runtime::RegisteredAction],
    (owner, label): (&str, &str),
    producers: &mut Producers,
    artifact_index: &mut ArtifactIndex,
    declared: &mut Declared,
    config: ConfigId,
    predeclared: impl Fn(&Path) -> bool,
) -> Result<Vec<bool>, String> {
    let mut shared = Vec::with_capacity(actions.len());
    for registered in actions {
        let producer = OutputProducer::action(owner, label, registered);
        let mut first = None;
        for (index, file) in registered.outputs.iter().enumerate() {
            let exec = PathBuf::from(&file.path);
            let sharing = register_output(producers, &exec, &producer)?;
            // The key covers the outputs: an action shares all of them with
            // one action, or none. A partial share would plan no node for
            // the action and leave its other outputs without a producing
            // action, so it is an internal error in every build.
            if index > 0 && sharing != first {
                return Err(partial_share_error(
                    registered, label, file, &sharing, &first,
                ));
            }
            first = first.or(sharing);
            let artifact = output_artifact(registered, file, &exec, &first, index);
            verify_declared_file(file, &artifact);
            register_artifact(artifact_index, file, &artifact);
            if first.is_none() || predeclared(&exec) {
                declared.insert(config, exec, artifact);
            } else {
                declared.insert_absent(config, exec, artifact);
            }
        }
        shared.push(first.is_some());
    }
    Ok(shared)
}

/// The internal error of an action sharing some of its outputs only
/// ([`register_action_outputs`]).
fn partial_share_error(
    registered: &crate::analysis_runtime::RegisteredAction,
    label: &str,
    file: &File,
    sharing: &Option<String>,
    first: &Option<String>,
) -> String {
    let shown = |shared: &Option<String>| {
        shared
            .as_ref()
            .map_or_else(|| "its own".to_owned(), |id| format!("{id}'s"))
    };
    format!(
        "internal error: action {} of {label}: output {} would be {} and its first output {} (a shared action shares every output; docs/SHAREABLE_ARTIFACTS.md)",
        registered.action.id,
        file.path,
        shown(sharing),
        shown(first)
    )
}

/// The Artifact of output `index` (`file`, at `exec`) of a registered
/// action, produced by the action itself or by the equal action `first`.
fn output_artifact(
    registered: &crate::analysis_runtime::RegisteredAction,
    file: &File,
    exec: &Path,
    first: &Option<String>,
    index: usize,
) -> Artifact {
    Artifact::new(
        exec.to_path_buf(),
        exec.to_path_buf(),
        Some((
            first
                .clone()
                .unwrap_or_else(|| registered.action.id.clone()),
            index,
        )),
        file.owner.clone(),
        file.is_directory,
        registered
            .build_info
            .as_ref()
            .is_some_and(|build_info| build_info.volatile)
            || registered.constant_metadata.contains(&index),
    )
    .with_symlink(file.is_symlink)
}

/// Whether Bazel plants the execroot entry for a source input. The execroot
/// symlink forest omits every top-level main-repository entry with a
/// `matchingEntry` (buildtool/SymlinkForest.java:425-442 with the main
/// repository's ignored subdirectories `withPrefix(workspace)`,
/// skyframe/SkyframeExecutor.java:3776-3793), so a declared source input
/// below such an entry is absent when the action runs. External repositories
/// are planted separately under `external/` and are unaffected.
/// TargetUtils.getExecutionInfo (packages/TargetUtils.java:53-63, 241-252):
/// the rule's tags that are execution requirements. Starlark actions get
/// them too (TargetUtils.getFilteredExecutionInfo, :271-301, with
/// --incompatible_allow_tags_propagation, default true).
pub(crate) fn rule_execution_info(rule: &Rule) -> BTreeSet<String> {
    let tags = match (&rule.native, &rule.custom) {
        (Some(native), _) => native.tags.clone(),
        (None, Some(custom)) => custom.declaration.builtin.target.tags.clone(),
        (None, None) => Vec::new(),
    };
    tags.into_iter()
        .filter(|tag| legal_execution_info_key(tag))
        .collect()
}

/// TargetUtils.legalExecInfoKeys (packages/TargetUtils.java:53-63): the
/// tags that are execution requirements, and the `execution_requirements`
/// keys a Starlark action keeps (TargetUtils.filter, :308-314).
pub(crate) fn legal_execution_info_key(key: &str) -> bool {
    [
        "block-",
        "requires-",
        "no-",
        "supports-",
        "disable-",
        "cpu:",
        "resources:",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
        || key == "local"
        || key == "worker-key-mnemonic"
}

/// A native rule's explicit boolean attribute (False when unset).
fn native_bool(rule: &Rule, name: &str) -> bool {
    rule.native.as_ref().is_some_and(|native| {
        matches!(
            native.attrs.get(name),
            Some(crate::custom_rule::AttrValue::Bool(true))
        )
    })
}

/// Whether `owner` is the canonical label of an external repository's
/// target ([`ArtifactData::external`]).
fn external_owner(owner: &str) -> bool {
    Label::parse_canonical(owner).is_ok_and(|label| !label.repository.is_empty())
}

fn planted(artifact: &Artifact, main_ignored: &IgnoredSubdirectories) -> bool {
    if artifact.producer.is_some() || artifact.external {
        return true;
    }
    match artifact.exec.components().next() {
        Some(Component::Normal(top)) => main_ignored
            .matching_entry(&top.to_string_lossy())
            .is_none(),
        _ => true,
    }
}

/// Source (non-generated) input paths of an action, deduplicated in order.
fn source_paths(inputs: &[Artifact]) -> Vec<PathBuf> {
    let mut seen = crate::path_key::PathSet::default();
    inputs
        .iter()
        .filter(|artifact| {
            artifact.producer.is_none()
                && seen.insert(crate::path_key::PathKey(artifact.real.as_path()))
        })
        .map(|artifact| artifact.real.to_path_buf())
        .collect()
}

/// [`source_paths`] sharing the artifacts' real paths (a shared input
/// group's, kept for the rest of the build).
fn shared_source_paths(inputs: &[Artifact]) -> Vec<crate::shared_path::SharedPath> {
    let mut seen = crate::path_key::PathSet::default();
    inputs
        .iter()
        .filter(|artifact| {
            artifact.producer.is_none()
                && seen.insert(crate::path_key::PathKey(artifact.real.as_path()))
        })
        .map(|artifact| artifact.real.clone())
        .collect()
}

/// `PERF-GROUPS` (BAZEL_RS_TIMING, PA-1): the planned actions holding shared
/// input groups (`holders`, `refs` group references), the distinct groups
/// and their entries, the entries the holders would list without sharing
/// (`listed_entries`), and the actions whose trees are listed instead
/// (`listed_tree_actions`, crate::scheduler::groups_apart).
fn report_input_groups(nodes: &[PlannedAction], listed_tree_actions: usize) {
    let entries = |group: &scheduler::InputGroup| {
        group.inputs.len() + group.dependencies.len() + group.empty_files.len()
    };
    let mut distinct: HashMap<*const scheduler::InputGroup, usize> = HashMap::new();
    let (mut holders, mut refs, mut listed) = (0usize, 0usize, 0usize);
    for node in nodes.iter().filter(|node| !node.groups.is_empty()) {
        holders += 1;
        for group in &node.groups {
            refs += 1;
            listed += entries(group);
            distinct.insert(Arc::as_ptr(group), entries(group));
        }
    }
    // The diagnostics stream (crate::snapshot::diag), like PERF-STAGE: never
    // part of what planning printed, which a snapshot hit replays.
    crate::snapshot::diag::line_fmt(format_args!(
        "PERF-GROUPS nodes={} holders={holders} refs={refs} distinct={} distinct_entries={} listed_entries={listed} listed_tree_actions={listed_tree_actions}",
        nodes.len(),
        distinct.len(),
        distinct.values().sum::<usize>(),
    ));
}

/// The source inputs of one planned action (ActionPlanning::source_inputs):
/// its own, then its shared input groups' (PA-1), which every action using
/// the group holds instead of a copy.
#[derive(Clone, Default)]
struct SourceInputs {
    /// [`source_paths`] of the action's own inputs, kept only when they are
    /// not the planned action's own listed sources (MEM2,
    /// [`SourceInputs::planned`]): every action kept a second copy of its
    /// source paths (~137 MB on ~/code's `bworker/wcb/...`) although they
    /// almost always are exactly its planned source inputs.
    own: Option<Vec<PathBuf>>,
    groups: Vec<Arc<scheduler::InputGroup>>,
    /// The groups' place among the own source paths (deduplicated in
    /// order, [`SourceInputs::own_where`] keeping every path): after this
    /// many of them (PlannedAction::groups_at); `None`: after all.
    own_at: Option<usize>,
}

/// A tool runfiles tree an action of the build used and its shared input
/// group (PA-1, ActionPlanning::input_groups).
struct ExpandedTree {
    tree: Arc<crate::analysis_runtime::ToolRunfilesTree>,
    group: Arc<scheduler::InputGroup>,
    /// T2: the provisional index reads of its fill ([`delta::ProvisionalRead`]).
    reads: Arc<[delta::ProvisionalRead]>,
}

impl SourceInputs {
    /// The source inputs of `planned`, planned from `inputs` whose
    /// [`source_paths`] are `own`, with its shared `groups`. `own` is
    /// dropped when it equals what [`SourceInputs::own_where`] (keeping
    /// every path) derives from the planned action (compared here, so the
    /// derivation is exact by
    /// construction: an unplanted source or an execution-path duplicate
    /// with another real path keeps the list).
    fn planned(
        own: Vec<PathBuf>,
        planned: &PlannedAction,
        groups: Vec<Arc<scheduler::InputGroup>>,
    ) -> Self {
        let derived = planned_source_paths(planned);
        let own = (!own.iter().map(PathBuf::as_path).eq(derived)).then_some(own);
        SourceInputs {
            own,
            groups,
            own_at: None,
        }
    }

    /// Whether `test` holds for a path `failing_sources_of` lists for `planned`
    /// (its own source paths, and its groups' when one of them is
    /// `flagged`), duplicates included.
    fn any_listed(
        &self,
        planned: &PlannedAction,
        flagged: &dyn Fn(&Arc<scheduler::InputGroup>) -> bool,
        test: &dyn Fn(&Path) -> bool,
    ) -> bool {
        let own = match &self.own {
            Some(own) => own.iter().any(|path| test(path)),
            None => planned.action.inputs.iter().any(|(real, _)| test(real)),
        };
        own || (self.groups.iter().any(flagged)
            && self
                .groups
                .iter()
                .any(|group| group.sources.iter().any(|path| test(path))))
    }

    /// [`source_paths`] of the action's own inputs for which `keep` holds
    /// (filtered before the deduplication: the same paths in the same
    /// order as filtering after it, since `keep` answers equal paths alike).
    fn own_where<'a>(
        &'a self,
        planned: &'a PlannedAction,
        keep: &dyn Fn(&Path) -> bool,
    ) -> Vec<&'a Path> {
        match &self.own {
            Some(own) => own
                .iter()
                .map(PathBuf::as_path)
                .filter(|path| keep(path))
                .collect(),
            None => {
                let mut seen = crate::path_key::PathSet::default();
                planned
                    .action
                    .inputs
                    .iter()
                    .map(|(real, _)| real.as_path())
                    .filter(|real| keep(real) && seen.insert(crate::path_key::PathKey(real)))
                    .collect()
            }
        }
    }

    /// Every source path of the action's listed inputs for which `keep`
    /// holds, deduplicated in order: [`Self::own_where`] followed by the
    /// groups'.
    fn listed_where<'a>(
        &'a self,
        planned: &'a PlannedAction,
        keep: &dyn Fn(&Path) -> bool,
    ) -> Vec<&'a Path> {
        if let Some(at) = self.own_at {
            // The groups between the own paths: one deduplication over the
            // listed order.
            // The shared runs there, the runfiles trees after all
            // (PlannedAction::groups_at).
            let own = self.own_where(planned, &|_| true);
            let at = at.min(own.len());
            let mut seen = crate::path_key::PathSet::default();
            let sources = |runfiles: bool| {
                self.groups
                    .iter()
                    .filter(move |group| group.runfiles == runfiles)
                    .flat_map(|group| group.sources.iter().map(|path| path.as_path()))
            };
            return own[..at]
                .iter()
                .copied()
                .chain(sources(false))
                .chain(own[at..].iter().copied())
                .chain(sources(true))
                .filter(|path| keep(path) && seen.insert(crate::path_key::PathKey(path)))
                .collect();
        }
        let mut paths = self.own_where(planned, keep);
        if self.groups.is_empty() {
            return paths;
        }
        let mut seen: crate::path_key::PathSet = paths
            .iter()
            .map(|path| crate::path_key::PathKey(path))
            .collect();
        for group in &self.groups {
            for path in &group.sources {
                if keep(path) && seen.insert(crate::path_key::PathKey(path)) {
                    paths.push(path);
                }
            }
        }
        paths
    }
}

/// The real paths of a planned action's own source inputs, deduplicated
/// in order: what [`source_paths`] gives for its inputs whenever every
/// source is planted and no two sources share an execution path.
fn planned_source_paths(planned: &PlannedAction) -> impl Iterator<Item = &Path> {
    let mut seen = crate::path_key::PathSet::default();
    planned
        .action
        .inputs
        .iter()
        .map(|(real, _)| real.as_path())
        .filter(move |real| seen.insert(crate::path_key::PathKey(real)))
}

/// The artifacts of a tool's runfiles tree staged at their tree paths
/// (SpawnInputExpander.addSingleRunfilesTreeToInputs,
/// exec/SpawnInputExpander.java:87-135; N23f) and the tree paths of its
/// empty files (parameter-file-like inputs without content,
/// VirtualActionInput.EMPTY_MARKER), in the tree's order. `resolve` is the
/// build's artifact lookup ([`Engine::indexed_artifact`]).
fn runfiles_tree_entries(
    tree: &crate::analysis_runtime::ToolRunfilesTree,
    owner: &str,
    resolve: &mut dyn FnMut(&File) -> Result<Option<Artifact>, String>,
) -> Result<(Vec<Artifact>, Vec<PathBuf>), String> {
    let mut artifacts = Vec::new();
    let mut empty_files = Vec::new();
    for (path, file) in tree.mapping() {
        let destination = Path::new(tree.directory()).join(path);
        match file {
            Some(file) => {
                let mut artifact = resolve(file)?.ok_or_else(|| {
                    format!(
                        "{owner}: tool runfile has no declared artifact: {}",
                        file.path
                    )
                })?;
                artifact.make_mut().exec = destination.into();
                artifacts.push(artifact);
            }
            None => empty_files.push(destination),
        }
    }
    Ok((artifacts, empty_files))
}

/// The shared input group of a tool's runfiles tree (PA-1): its entries
/// ([`runfiles_tree_entries`]) as [`plan_action`] lists inputs — a
/// generated artifact as a dependency, a planted source as a source input,
/// constant-metadata and tree artifacts marked — plus every source path and
/// whether its namespace is valid on its own
/// (crate::scheduler::group_namespace_valid). A tree's destinations are
/// distinct (one per tree path), so every entry is listed.
fn runfiles_input_group(
    root: &Path,
    artifacts: Vec<Artifact>,
    empty_files: Vec<PathBuf>,
    main_ignored: &IgnoredSubdirectories,
) -> scheduler::InputGroup {
    input_group(root, true, artifacts, empty_files, main_ignored)
}

/// The shared input group of `artifacts` below `root` ([`runfiles_input_group`]
/// for a tool's runfiles tree; [`SharedInputs::groups`] for a shared run).
fn input_group(
    root: &Path,
    runfiles: bool,
    artifacts: Vec<Artifact>,
    empty_files: Vec<PathBuf>,
    main_ignored: &IgnoredSubdirectories,
) -> scheduler::InputGroup {
    let tree_inputs: Vec<PathBuf> = artifacts
        .iter()
        .filter(|artifact| artifact.directory)
        .map(|artifact| artifact.exec.to_path_buf())
        .collect();
    let symlink_inputs: Vec<PathBuf> = artifacts
        .iter()
        .filter(|artifact| artifact.file.is_symlink)
        .map(|artifact| artifact.exec.to_path_buf())
        .collect();
    let namespace = scheduler::group_namespace_valid(
        root,
        artifacts
            .iter()
            .map(|artifact| artifact.exec.as_path())
            .chain(empty_files.iter().map(PathBuf::as_path))
            .collect(),
    );
    let sources = shared_source_paths(&artifacts);
    let mut inputs = Vec::new();
    let mut dependencies = Vec::new();
    let mut constant_metadata = Vec::new();
    for artifact in artifacts {
        if artifact.constant_metadata {
            constant_metadata.push(artifact.exec.to_path_buf());
        }
        if let Some((action_id, output_index)) = &artifact.producer {
            dependencies.push(Dependency {
                action_id: action_id.clone(),
                output_index: *output_index,
                destination: artifact.exec.clone(),
            });
        } else if planted(&artifact, main_ignored) {
            inputs.push((artifact.real.clone(), artifact.exec.clone()));
        }
    }
    // A tree input is listed (a planted source or a generated input), as
    // validate_structure requires of the executed action (the predicate a
    // decoded group's flag is recomputed with, InputGroup::listed_valid).
    let valid = namespace
        && scheduler::tree_inputs_listed(&inputs, &dependencies, &tree_inputs)
        && scheduler::tree_inputs_listed(&inputs, &dependencies, &symlink_inputs);
    scheduler::InputGroup {
        root: root.to_path_buf(),
        runfiles,
        inputs,
        dependencies,
        tree_inputs,
        symlink_inputs,
        constant_metadata,
        empty_files,
        sources,
        valid,
    }
}

/// `file` with `suffix` appended to its paths (RunfilesSupport's derived
/// artifacts next to the executable).
fn suffixed_file(file: &File, suffix: &str) -> File {
    File::new(FileData {
        is_directory: false,
        is_symlink: false,
        path: format!("{}{suffix}", file.path),
        short_path: format!("{}{suffix}", file.short_path),
        owner: file.owner.clone(),
        is_source: false,
    })
}

impl Engine {
    /// Whether any registered action of a target needs the workspace status
    /// artifacts registered: an action input of a status file
    /// (ctx.info_file/ctx.version_file) or an
    /// actions.transform_{version,info}_file registration.
    fn workspace_status_needed(registered: &[crate::analysis_runtime::RegisteredAction]) -> bool {
        registered.iter().any(|action| {
            action
                .inputs
                .iter()
                .any(crate::analysis_runtime::is_workspace_status_file)
                || action.build_info.is_some()
        })
    }

    /// Plan the ONE BazelWorkspaceStatusAction of this build (N63
    /// follow-up), register its two artifacts as the status Files'
    /// (`artifact_index`, W1b) and return them, stable first. Bazel has
    /// one action with both outputs (BazelWorkspaceStatusModule.java
    /// :87-98, outputs ImmutableSet.of(stableStatus, volatileStatus)) and
    /// adds both artifacts to artifactsToBuild unconditionally on every
    /// executing build (BuildView.createResult :647-650,675;
    /// WorkspaceStatusAction.executeUnconditionally/isVolatile
    /// :186-194), so this runs once per build/test/run invocation that
    /// executes — regardless of consumers — and never under --nobuild
    /// (no execution phase) or on `query` (no BuildView at all). The
    /// computation itself is OnceLock-guarded (computed exactly once per
    /// invocation, also under N62 parallel planning).
    ///
    /// The native executor has no two-output write transform, so the one
    /// logical action is two write nodes sharing the computed status: the
    /// stable node (content-keyed: a cache hit while the stable status is
    /// unchanged, maybeUpdateContent :205-209) and the volatile node
    /// (content-keyed on the volatile bytes but constant metadata, so
    /// consumers never re-key on the changing timestamp). A failed status
    /// computation leaves ONE failing node (volatile-status.txt) — Bazel's
    /// one action fails once — so the build reports a single
    /// `Failed to determine workspace status: ...` line. Since the
    /// plan/execute split (L2-W4) both nodes are planned as placeholders
    /// (Transform::WorkspaceStatus) whatever the status, and the planned
    /// request's finalize (crate::request) writes the status into them or
    /// lays the failure out.
    #[allow(clippy::too_many_arguments)]
    fn ensure_workspace_status(
        &self,
        plan: &mut Option<WorkspaceStatusPlan>,
        nodes: &mut lowering::PlannedNodes,
        producers: &mut Producers,
        #[allow(unused_variables)] client_environment: &ClientEnvironment,
        status_client_environment: &ClientEnvironment,
        artifact_index: &ArtifactIndex,
    ) -> Result<[Artifact; 2], String> {
        self.ensure_workspace_status_with(
            plan,
            &mut |node| nodes.push(node),
            producers,
            status_client_environment,
            artifact_index,
        )
    }

    /// [`Self::ensure_workspace_status`] placing its nodes with `push` (a
    /// commit delta's, crate::engine::delta).
    fn ensure_workspace_status_with(
        &self,
        plan: &mut Option<WorkspaceStatusPlan>,
        push: &mut dyn FnMut(PlannedAction),
        producers: &mut Producers,
        status_client_environment: &ClientEnvironment,
        artifact_index: &ArtifactIndex,
    ) -> Result<[Artifact; 2], String> {
        if self.semantic_only() {
            let artifacts = [
                Artifact::workspace_status("stable-status.txt", None, false),
                Artifact::workspace_status("volatile-status.txt", None, true),
            ];
            for artifact in &artifacts {
                register_artifact(artifact_index, &artifact.file, artifact);
            }
            return Ok(artifacts);
        }
        if order_audit::enabled() && plan.is_none() {
            order_audit::note_status_first_need();
        }
        if !self.execute_build {
            // --nobuild: no execution phase, no status action. Consumers
            // of the status files still resolve their artifacts below
            // (ctx.info_file is an analysis-time File value).
            if plan.is_none() {
                let client_env = status_client_environment
                    .get_or_init(|| Arc::new(crate::action_env::client_environment()));
                let computed = self.workspace_status_computed(client_env).clone_status();
                *plan = Some(WorkspaceStatusPlan {
                    computed,
                    stable: Artifact::workspace_status("stable-status.txt", None, false),
                    volatile: Artifact::workspace_status("volatile-status.txt", None, true),
                });
            }
        } else if plan.is_none() {
            let client_env = status_client_environment
                .get_or_init(|| Arc::new(crate::action_env::client_environment()));
            // The status is computed here, during planning, as before the
            // plan/execute split: the status command's stderr is the
            // build's stderr at this point, and build-info callbacks read
            // the result (resolve_build_info). The planned nodes are
            // placeholders (L2-W4): a planned request holds no status, its
            // finalize writes this one (crate::request; a failed status
            // becomes ONE failing #volatile node there, which the stable
            // file's consumers then depend on).
            let computed = self.workspace_status_computed(client_env);
            let owner = "@bazel_tools//tools:internal_platform";
            // The build-data-root execution paths of the status files
            // (SkyframeExecutor.java:1474-1496: bazel-out/stable-status.txt
            // and bazel-out/volatile-status.txt).
            let stable_path = PathBuf::from("bazel-out/stable-status.txt");
            let volatile_path = PathBuf::from("bazel-out/volatile-status.txt");
            let producer = OutputProducer::native(owner);
            register_output(producers, &stable_path, &producer)?;
            register_output(producers, &volatile_path, &producer)?;
            let placeholder = |id: &str, output: PathBuf, volatile: bool| -> PlannedAction {
                PlannedAction {
                    action: Action {
                        id: id.to_owned(),
                        outputs: vec![output],
                        extra: crate::action::ActionExtra {
                            transform: Some(crate::action::Transform::WorkspaceStatus { volatile }),
                            mnemonic: "BazelWorkspaceStatusAction".to_owned(),
                            ..crate::action::ActionExtra::default()
                        },
                        ..Action::default()
                    },
                    dependencies: Vec::new(),
                    deferred: None,
                    groups: Vec::new(),
                    groups_at: None,
                }
            };
            push(placeholder(
                crate::request::STABLE_STATUS_ID,
                stable_path,
                false,
            ));
            push(placeholder(
                crate::request::VOLATILE_STATUS_ID,
                volatile_path,
                true,
            ));
            // The planned status artifacts carry the status Files
            // (Artifact::workspace_status, 1a91e19), produced by the
            // placeholders; a failed status keeps them: finalize redirects
            // the stable file's consumers to the one failing #volatile node.
            *plan = Some(WorkspaceStatusPlan {
                computed: computed.clone_status(),
                stable: Artifact::workspace_status(
                    "stable-status.txt",
                    Some((crate::request::STABLE_STATUS_ID.to_owned(), 0)),
                    false,
                ),
                volatile: Artifact::workspace_status(
                    "volatile-status.txt",
                    Some((crate::request::VOLATILE_STATUS_ID.to_owned(), 0)),
                    true,
                ),
            });
        }
        let planned = plan.as_ref().expect("just planned");
        for (name, artifact) in [
            ("stable-status.txt", &planned.stable),
            ("volatile-status.txt", &planned.volatile),
        ] {
            // The File ctx.info_file / ctx.version_file hold is the status
            // artifact's own File (Artifact::workspace_status): the one File
            // every view hands out, as for a rule's declared output.
            let file = crate::analysis_runtime::workspace_status_file(name);
            verify_declared_file(&file, artifact);
            register_artifact(artifact_index, &file, artifact);
        }
        Ok([planned.stable.clone(), planned.volatile.clone()])
    }

    /// The Artifact `file` resolves to in the build's one index (W1b), or
    /// `None` when it is not registered. A workspace status File that no
    /// target registered yet (no action input or DefaultInfo file of its
    /// own needed it) is registered here, on the lookup that reaches it,
    /// and looked up again: a status file in a runfiles tree, an output
    /// group or an aspect's outputs resolves — to the planned status
    /// artifact, or the bare one under --nobuild — whichever other targets
    /// the build has, as Bazel's status artifacts always exist.
    #[allow(clippy::too_many_arguments)]
    fn indexed_artifact(
        &self,
        file: &File,
        artifact_index: &mut ArtifactIndex,
        workspace_status: &mut Option<WorkspaceStatusPlan>,
        nodes: &mut lowering::PlannedNodes,
        producers: &mut Producers,
        client_environment: &ClientEnvironment,
        status_client_environment: &ClientEnvironment,
    ) -> Result<Option<Artifact>, String> {
        if let Some(artifact) = artifact_index.get(file) {
            return Ok(Some(artifact.clone()));
        }
        if !crate::analysis_runtime::is_workspace_status_file(file) {
            return Ok(None);
        }
        self.ensure_workspace_status(
            workspace_status,
            nodes,
            producers,
            client_environment,
            status_client_environment,
            artifact_index,
        )?;
        Ok(artifact_index.get(file))
    }

    /// Resolve one actions.transform_{version,info}_file registration
    /// (N63): evaluate the Starlark translation callback against the
    /// build's workspace status and rewrite the action into a
    /// TemplateKeyed expansion (BuildInfoFileWriteAction.execute
    /// :121-176 parses the status file, calls the callback and expands
    /// the template; the native computes the same substitutions during
    /// planning). The key is Bazel's computeKey (:189-197) — GUID,
    /// isVolatile, the callback's bzl digest — plus the template input's
    /// digest, EXCLUDING the substitutions: for the volatile variant the
    /// status input is constant metadata
    /// (StarlarkActionFactory.transformBuildInfoFile :510-519), so a
    /// changed timestamp produces new substitutions under the SAME key
    /// and the cached volatile_file.h is not rewritten (the volatile
    /// output is itself constant metadata, so consumers do not re-key
    /// either). The stable variant keys its status input regularly: a
    /// changed stable key re-keys and re-executes it, like Bazel's
    /// regular derived artifact.
    fn resolve_build_info(
        &self,
        plan: &Option<WorkspaceStatusPlan>,
        registered: &mut crate::analysis_runtime::RegisteredAction,
    ) -> Result<(), String> {
        let Some(build_info) = registered.build_info.take() else {
            return Ok(());
        };
        let computed = plan
            .as_ref()
            .map(|plan| &plan.computed)
            .ok_or_else(|| "build info action without a workspace status plan".to_owned())?;
        let status = match computed {
            crate::workspace_status::ComputedWorkspaceStatus::Ok(status) => status,
            crate::workspace_status::ComputedWorkspaceStatus::Failed(error) => {
                registered.action.extra.transform = Some(crate::action::Transform::Unsupported {
                    message: format!(
                        "TranslateBuildInfo {} failed: Failed to determine workspace status: {}",
                        if build_info.volatile {
                            "volatile-status.txt"
                        } else {
                            "stable-status.txt"
                        },
                        error.0
                    ),
                });
                return Ok(());
            }
        };
        let values = if build_info.volatile {
            &status.volatile_bytes
        } else {
            &status.stable_bytes
        };
        let parsed = crate::workspace_status::parse_values(values);
        // BuildInfoFileWriteAction.execute :128-141: one positional dict
        // argument, a fresh transient Starlark thread
        // ("translate_build_info_file").
        let substitutions = starlark::environment::Module::with_temp_heap(|module| {
            let mut eval = starlark::eval::Evaluator::new(&module);
            let dict = module.heap().alloc(starlark::values::dict::AllocDict(
                parsed.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            ));
            let function = module
                .heap()
                .access_owned_frozen_value(&build_info.function);
            let returned = eval
                .eval_function(function, &[dict], &[])
                .map_err(|error| error.to_string())?;
            let dict = starlark::values::dict::DictRef::from_value(returned)
                .ok_or("the transform_func callback must return a dict of strings to strings")?;
            let mut pairs = Vec::new();
            for (key, value) in dict.iter() {
                let key = key.unpack_str().ok_or(
                    "the transform_func callback must return a dict of strings to strings",
                )?;
                let value = value.unpack_str().ok_or(
                    "the transform_func callback must return a dict of strings to strings",
                )?;
                pairs.push((
                    crate::bazel_bytes::internal_bytes(key).into_owned(),
                    crate::bazel_bytes::internal_bytes(value).into_owned(),
                ));
            }
            Ok::<_, String>(pairs)
        })?;
        // The template is the registration's second input (the status file
        // first, like BuildInfoFileWriteAction's inputs).
        let template = registered
            .inputs
            .get(1)
            .map(|file| PathBuf::from(&file.path))
            .ok_or_else(|| "build info action has no template input".to_owned())?;
        // The keyed part of the callback result: for the volatile variant,
        // every substitution except the timestamp one(s) — BUILD_TIMESTAMP
        // (and the FORMATTED_DATE-derived values of the Java callback)
        // change every build and must not re-key the action (BLOCKER 2);
        // the SCM keys are what actually distinguish volatile outputs.
        // Stable: the whole result (also keyed regularly via the status
        // input; identical either way).
        let keyed_substitutions: Vec<(Vec<u8>, Vec<u8>)> = if build_info.volatile {
            substitutions
                .iter()
                .filter(|(key, _)| {
                    !matches!(
                        key.as_slice(),
                        b"{BUILD_TIMESTAMP}"
                            | b"{build.time}"
                            | b"{build.timestamp}"
                            | b"{build.timestamp.as.int}"
                    )
                })
                .cloned()
                .collect()
        } else {
            substitutions.clone()
        };
        registered.action.extra.transform = Some(crate::action::Transform::TemplateKeyed {
            template,
            substitutions,
            keyed_substitutions,
            executable: false,
            volatile: build_info.volatile,
            callback_digest: build_info.callback_digest.clone(),
        });
        Ok(())
    }
}

/// Every artifact of `inputs` listed in `action` at its execution path,
/// the way [`plan_action`] validates them; tree artifact inputs are staged
/// and keyed as directories.
fn list_artifacts(action: &mut Action, inputs: &[Artifact]) {
    action.inputs = inputs
        .iter()
        .map(|artifact| (artifact.real.clone(), artifact.exec.clone()))
        .collect();
    action.extra.tree_inputs = inputs
        .iter()
        .filter(|artifact| artifact.directory)
        .map(|artifact| artifact.exec.to_path_buf())
        .collect();
    // Unresolved symlink artifacts are read and staged as symlinks
    // (crate::action::ActionExtra::symlink_inputs).
    action.extra.symlink_inputs = inputs
        .iter()
        .filter(|artifact| artifact.file.is_symlink)
        .map(|artifact| artifact.exec.to_path_buf())
        .collect();
}

#[cfg(test)]
fn plan_action(
    action: Action,
    inputs: Vec<Artifact>,
    main_ignored: &IgnoredSubdirectories,
    client_environment: &ClientEnvironment,
) -> Result<PlannedAction, String> {
    plan_listed_action(
        action,
        &inputs,
        main_ignored,
        client_environment,
        false,
        None,
    )
    .map(|(planned, _)| planned)
}

/// [`plan_action`] with the action's [`SourceInputs`] (its `groups`
/// shared): [`SourceInputs::planned`] of [`source_paths`], derived without
/// listing or comparing the paths when planning dropped no source input
/// but later occurrences at their first one's real path (then the planned
/// action lists the sources' real paths in their order, so both
/// deduplicate to the same paths). `listed`: `action` already lists
/// `inputs` ([`list_artifacts`]) and passed [`action::validate_structure`]
/// so (the shared-group check of [`Engine::commit_action`]); resolving the
/// inherited environment then changes nothing that check covers.
/// An action's inputs from its own ones and, when it lists a shared run
/// (SharedInputs), that run inserted at its start.
fn with_shared_inputs(
    own: &[Artifact],
    shared: Option<(usize, &Arc<SharedInputs>)>,
) -> Vec<Artifact> {
    let Some((start, shared)) = shared else {
        return own.to_vec();
    };
    let mut inputs = Vec::with_capacity(own.len() + shared.artifacts.len());
    inputs.extend_from_slice(&own[..start]);
    inputs.extend(shared.artifacts.iter().cloned());
    inputs.extend_from_slice(&own[start..]);
    inputs
}

/// Where a node whose own inputs are `own` holds a shared run's `groups`
/// listed at `start` ([`scheduler::PlannedAction::groups_at`]):
/// `Some(None)` at the end (after all of its own), `Some(Some(at))` in the
/// middle, counting the own source and generated inputs planning
/// keeps before it ([`plan_listed_action`]). In the middle only groups
/// listable there ([`scheduler::InputGroup::listable_between`]); `None`
/// when the run cannot be held so, or when the own inputs repeat an
/// execution path (planning keeps their first occurrence, which then could
/// lie on either side).
#[allow(clippy::option_option)]
fn groups_at(
    own: &[Artifact],
    start: usize,
    groups: &[Arc<scheduler::InputGroup>],
    main_ignored: &IgnoredSubdirectories,
) -> Option<Option<scheduler::GroupsAt>> {
    if start > own.len() {
        return None;
    }
    if start == own.len() {
        return Some(None);
    }
    if !groups.iter().all(|group| group.listable_between()) {
        return None;
    }
    let occurrences = input_occurrences(own).ok()?;
    if occurrences
        .iter()
        .any(|occurrence| *occurrence != Occurrence::Kept)
    {
        return None;
    }
    let (mut inputs, mut dependencies) = (0u32, 0u32);
    for artifact in &own[..start] {
        if artifact.producer.is_some() {
            dependencies += 1;
        } else if planted(artifact, main_ignored) {
            inputs += 1;
        }
    }
    Some(Some(scheduler::GroupsAt {
        inputs,
        dependencies,
    }))
}

/// Whether planned actions hold a shared run of inputs as one group
/// ([`lower_action`]); `BAZEL_RS_RUN_GROUPS=0` lists every run in full
/// (the A/B check of the listings: the action dump is the same).
fn run_groups() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        // snapshot-unrecorded: a representation switch; every action lists the same inputs either way.
        std::env::var_os("BAZEL_RS_RUN_GROUPS").is_none_or(|value| value != "0")
    });
    *ON
}

/// The pure part of [`Engine::commit_action`] (P4, crate::engine::lowering):
/// whether the action's tool runfiles groups stay shared — listing them
/// could change nothing but the list (crate::scheduler::groups_apart): no
/// entry would be dropped as a duplicate and the listed action validates
/// exactly when its own part does — and the planned node. Groups that
/// cannot stay shared are listed in the action where it is placed
/// ([`Engine::commit_listed_action`]), as without sharing.
fn lower_action(
    listing: lowering::Listing,
    groups: Vec<Arc<scheduler::InputGroup>>,
    environment: Option<Arc<BTreeMap<String, std::ffi::OsString>>>,
) -> Result<lowering::Lowered, String> {
    lowering::test_failure(&listing.action.id)?;
    let lowering::Listing {
        mut action,
        own,
        runfiles_trees,
        deferred,
        owner,
        main_ignored,
        shared,
    } = listing;
    // A shared run, held as a group when listing it changes nothing but
    // the list: none of the action's own execution paths after the run is
    // one of the run's, the ones before it at the run's paths are the same
    // artifacts (planning drops the run's later occurrences: the group
    // leaves them out, SharedInputs::group_beside), and the listed action
    // validates (checked against the run's namespace,
    // SharedInputs::validate). The node holds the group at the run's place
    // among its own inputs (PlannedAction::groups_at), not a copy of the
    // run's entries; the scheduler validates it listed. Beside a tool's
    // runfiles trees (a PyCompile's precompiler) only when they stay shared
    // as they would without the run's group (scheduler::groups_apart, the
    // run apart from their roots); they stay after all of its own inputs.
    if let Some((start, run)) = &shared
        && run_groups()
        && let Some(group) = run.group_beside(&own, *start, &main_ignored)
        && let Some(at) = groups_at(&own, *start, std::slice::from_ref(&group), &main_ignored)
    {
        list_artifacts(&mut action, &own);
        let apart = groups.is_empty()
            || (scheduler::groups_apart(&action, &groups) && run.apart_from(&groups));
        if apart && run.validate(&action) {
            debug_assert!(
                {
                    let mut full = action.clone();
                    list_artifacts(&mut full, &with_shared_inputs(&own, Some((*start, run))));
                    action::validate_structure(&full).is_ok()
                        && (groups.is_empty() || scheduler::groups_apart(&full, &groups))
                },
                "internal error: the shared-run validation of {} differs from the full one",
                action.id
            );
            let client_environment = ClientEnvironment::new();
            if let Some(environment) = environment {
                let _ = client_environment.set(environment);
            }
            let mut held = Vec::with_capacity(1 + groups.len());
            held.push(group);
            held.extend(groups);
            let id = action.id.clone();
            let (mut planned, mut sources) = plan_action_sources(
                action,
                &own,
                &main_ignored,
                &client_environment,
                true,
                held.clone(),
                None,
            )?;
            if at.is_some() {
                sources.own_at = Some(source_paths(&own[..*start]).len());
            }
            planned.groups = held;
            planned.groups_at = at;
            planned.deferred = deferred;
            return Ok(lowering::Lowered::Node {
                planned: Box::new(planned),
                sources: Some((id, sources)),
            });
        }
    }
    // The action's inputs: its own with the shared run at its start.
    let own = match &shared {
        Some((start, shared)) => with_shared_inputs(&own, Some((*start, shared))),
        None => own,
    };
    let client_environment = ClientEnvironment::new();
    if let Some(environment) = environment {
        let _ = client_environment.set(environment);
    }
    let shared_inputs = shared.as_ref().map(|(start, shared)| (*start, &**shared));
    let shared_groups = !groups.is_empty()
        && {
            list_artifacts(&mut action, &own);
            match shared_inputs {
                // The shared inputs are checked once (SharedInputs): the
                // action's own listing here, theirs from the memo. The
                // planning below clears the listing.
                Some((start, shared)) => {
                    let end = start + shared.artifacts.len();
                    let listed = std::mem::take(&mut action.inputs);
                    action.inputs = listed[..start]
                        .iter()
                        .chain(&listed[end..])
                        .cloned()
                        .collect();
                    let apart =
                        scheduler::groups_apart(&action, &groups) && shared.apart_from(&groups);
                    let valid = apart && shared.validate(&action);
                    action.inputs = listed;
                    debug_assert!(
                        !apart || scheduler::groups_apart(&action, &groups),
                        "internal error: the shared-input group check of {} differs from the full one",
                        action.id
                    );
                    if valid {
                        debug_assert!(
                            action::validate_structure(&action).is_ok(),
                            "internal error: the shared-input validation of {} differs from the full one",
                            action.id
                        );
                        true
                    } else {
                        apart && action::validate_structure(&action).is_ok()
                    }
                }
                None => {
                    scheduler::groups_apart(&action, &groups)
                        && action::validate_structure(&action).is_ok()
                }
            }
        };
    if shared_groups {
        let id = action.id.clone();
        let (mut planned, sources) = plan_action_sources(
            action,
            &own,
            &main_ignored,
            &client_environment,
            true,
            groups.clone(),
            shared_inputs,
        )?;
        planned.groups = groups;
        planned.deferred = deferred;
        return Ok(lowering::Lowered::Node {
            planned: Box::new(planned),
            sources: Some((id, sources)),
        });
    }
    if !groups.is_empty() {
        // Listed where it is placed: its trees' entries resolve there.
        return Ok(lowering::Lowered::Listing(Box::new(lowering::Listing {
            action,
            own,
            runfiles_trees,
            deferred,
            owner,
            main_ignored,
            shared,
        })));
    }
    let id = action.id.clone();
    let (mut planned, sources) = plan_action_sources(
        action,
        &own,
        &main_ignored,
        &client_environment,
        false,
        Vec::new(),
        shared_inputs,
    )?;
    planned.deferred = deferred;
    Ok(lowering::Lowered::Node {
        planned: Box::new(planned),
        sources: Some((id, sources)),
    })
}

/// The planned node of a native runfiles action (P4: lowered like a
/// Starlark action's, crate::engine::lowering). Native transforms inherit
/// no client environment (crate::action_env).
fn lower_native_action(
    action: Action,
    inputs: &[Artifact],
    main_ignored: &IgnoredSubdirectories,
) -> Result<lowering::Lowered, String> {
    lowering::test_failure(&action.id)?;
    let id = action.id.clone();
    let (planned, sources) = plan_action_sources(
        action,
        inputs,
        main_ignored,
        &ClientEnvironment::new(),
        false,
        Vec::new(),
        None,
    )?;
    Ok(lowering::Lowered::Node {
        planned: Box::new(planned),
        sources: Some((id, sources)),
    })
}

fn plan_action_sources(
    action: Action,
    inputs: &[Artifact],
    main_ignored: &IgnoredSubdirectories,
    client_environment: &ClientEnvironment,
    listed: bool,
    groups: Vec<Arc<scheduler::InputGroup>>,
    shared: Option<(usize, &SharedInputs)>,
) -> Result<(PlannedAction, SourceInputs), String> {
    let (mut planned, dropped_source) = plan_listed_action(
        action,
        inputs,
        main_ignored,
        client_environment,
        listed,
        shared,
    )?;
    // Equal source input lists are one shared list (mem4).
    planned.action.inputs = std::mem::take(&mut planned.action.inputs).shared();
    let sources = if dropped_source {
        SourceInputs::planned(source_paths(inputs), &planned, groups)
    } else {
        debug_assert!(
            SourceInputs::planned(source_paths(inputs), &planned, Vec::new())
                .own
                .is_none(),
            "internal error: the source inputs of {} differ from its planned ones",
            planned.action.id
        );
        SourceInputs {
            own: None,
            groups,
            own_at: None,
        }
    };
    Ok((planned, sources))
}

/// Per input of an action: the first occurrence of its execution path
/// (`Kept`), a later one of a source at the same real path as the kept one
/// (`SameReal`: dropping it changes no real-path list deduplicated in
/// order, [`source_paths`]), or any other later one (`Other`).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Occurrence {
    Kept,
    SameReal,
    Other,
}

/// What identifies an input at an execution path ([`plan_listed_action`]):
/// (directory, its producer class, owner of a source).
type InputIdentity<'a> = (bool, Option<usize>, &'a str);

fn input_identity(artifact: &Artifact) -> InputIdentity<'_> {
    (
        artifact.directory,
        artifact.producer_class(),
        if artifact.producer.is_some() {
            ""
        } else {
            artifact.owner.as_str()
        },
    )
}

/// The occurrence of a later input at the execution path of the kept
/// `known` (its identity and real path); `None`: another artifact.
fn later_occurrence(known: (InputIdentity<'_>, &Path), artifact: &Artifact) -> Option<Occurrence> {
    if known.0 != input_identity(artifact) {
        return None;
    }
    // Bytes: equal bytes are equal paths (a conservative test, and no
    // component parsing per input).
    Some(if known.1.as_os_str() == artifact.real.as_os_str() {
        Occurrence::SameReal
    } else {
        Occurrence::Other
    })
}

/// The [`Occurrence`] of every input, in order. Inputs at one execution
/// path must be one artifact without its owner (Artifact.equalsWithoutOwner):
/// the first different one fails.
fn input_occurrences(inputs: &[Artifact]) -> Result<Vec<Occurrence>, String> {
    use std::os::unix::ffi::OsStrExt;
    let mut occurrences = Vec::with_capacity(inputs.len());
    let mut seen: crate::fast_hash::FxHashMap<&[u8], (InputIdentity<'_>, &Path)> =
        crate::fast_hash::FxHashMap::with_capacity_and_hasher(inputs.len(), Default::default());
    for artifact in inputs {
        match seen.entry(artifact.exec.as_os_str().as_bytes()) {
            std::collections::hash_map::Entry::Occupied(previous) => {
                let occurrence = later_occurrence(*previous.get(), artifact).ok_or_else(|| {
                    format!(
                        "different artifacts map to the same execution path: {}",
                        artifact.exec.display()
                    )
                })?;
                occurrences.push(occurrence);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((input_identity(artifact), artifact.real.as_path()));
                occurrences.push(Occurrence::Kept);
            }
        }
    }
    Ok(occurrences)
}

/// A shared run's group, or none when it cannot be one ([`SharedInputs::group_beside`]).
type RunGroup = Option<Arc<scheduler::InputGroup>>;

/// The inputs many actions share, resolved once per build
/// (crate::input_segment): the artifacts of a memoized depset walk's files
/// ([`crate::starlark_types::FlatFiles`]), the namespace of their execution
/// paths and their own [`Occurrence`]s, so the commit of each action that
/// lists them checks only its own inputs and their relation to these.
struct SharedInputs {
    /// Keeps the walk (and so its address, the memo's key) alive.
    _files: Arc<crate::starlark_types::FlatFiles>,
    artifacts: Vec<Artifact>,
    /// The namespace of their execution paths, which also indexes each
    /// path's first occurrence by its hash ([`SharedInputs::first`]): the
    /// walk's own ([`crate::starlark_types::FlatFiles::namespace`], the same
    /// paths: computed once for the analysis's checks and the planning's)
    /// unless an artifact's execution path is not its File's.
    namespace: Option<action::InputNamespace>,
    /// The run's own occurrences; `None` when two of its artifacts share an
    /// execution path (the action's planning reports it).
    occurrences: Option<Vec<Occurrence>>,
    /// Whether no shared execution path is, contains or lies below a
    /// group root ([`scheduler::groups_apart`]), by root.
    apart: std::sync::Mutex<HashMap<PathBuf, bool>>,
    /// T2: the provisional index reads of its fill ([`delta::ProvisionalRead`]).
    reads: Arc<[delta::ProvisionalRead]>,
    /// The run as a shared input group ([`SharedInputs::group`]), computed
    /// on first use with the main repository's ignored directories (by
    /// address: the build's one set).
    group: std::sync::OnceLock<(usize, Option<Arc<scheduler::InputGroup>>)>,
    /// The run's groups without the entries an action's earlier own inputs
    /// list first ([`SharedInputs::group_beside`]), by the main
    /// repository's ignored directories (address) and the left-out
    /// positions.
    beside: std::sync::Mutex<HashMap<(usize, Vec<u32>), RunGroup>>,
}

impl SharedInputs {
    /// The shared inputs of `files` in `memo` (by the walk's address),
    /// resolved through `artifact_index` on first use; `None` when one of
    /// them has no artifact (the action's own resolution reports it).
    #[cfg(test)]
    fn resolve(
        memo: &delta::InputMemos,
        artifact_index: &ArtifactIndex,
        files: &Arc<crate::starlark_types::FlatFiles>,
    ) -> Option<Arc<SharedInputs>> {
        let address = Arc::as_ptr(files) as usize;
        memo.get_or_fill(&address, || {
            Ok::<_, std::convert::Infallible>(Self::of(&|file| artifact_index.get(file), files))
        })
        .unwrap_or_else(|never| match never {})
    }

    /// The shared inputs of `files`, resolved through `lookup`; `None` when
    /// one of them has no artifact.
    fn of(
        lookup: &dyn Fn(&File) -> Option<Artifact>,
        files: &Arc<crate::starlark_types::FlatFiles>,
    ) -> Option<SharedInputs> {
        use std::os::unix::ffi::OsStrExt;
        let artifacts = files
            .files()
            .iter()
            .map(lookup)
            .collect::<Option<Vec<_>>>()?;
        let exec = |index: usize| artifacts[index].exec.as_os_str().as_bytes();
        let paths = files.files();
        let namespace =
            if artifacts.iter().zip(paths).all(|(artifact, file)| {
                artifact.exec.as_os_str().as_bytes() == file.path.as_bytes()
            }) {
                // The same function of the same paths as the walk's own.
                files.namespace.get_or_init(|| {
                    action::InputNamespace::of(paths.len(), &|index| paths[index].path.as_bytes())
                });
                None
            } else {
                Some(action::InputNamespace::of(artifacts.len(), &exec))
            };
        let mut occurrences = input_occurrences(&artifacts).ok();
        {
            let namespace = namespace
                .as_ref()
                .or_else(|| files.namespace.get())
                .expect("the namespace was computed");
            for index in 0..artifacts.len() {
                let bytes = exec(index);
                let known = namespace
                    .first_by_hash(bytes)
                    .expect("every path is in its namespace");
                // Two paths of one hash: the run's occurrences are not reused.
                if exec(known as usize) != bytes || u32::try_from(index).is_err() {
                    occurrences = None;
                }
            }
        }
        Some(SharedInputs {
            _files: Arc::clone(files),
            artifacts,
            namespace,
            occurrences,
            apart: Default::default(),
            reads: Arc::from(Vec::new()),
            group: std::sync::OnceLock::new(),
            beside: Default::default(),
        })
    }

    /// The run as one shared input group (below the empty root: every
    /// path), listed exactly as the run, or `None` when it cannot be: an
    /// execution path listed twice in the run, or a group whose namespace
    /// is not valid on its own (crate::scheduler::InputGroup). Planned
    /// actions listing the run hold this group instead of a copy of its
    /// entries ([`lower_action`]), as Bazel's actions hold the NestedSet
    /// (a C++ compilation context's headers) they share.
    fn group(
        &self,
        main_ignored: &Arc<IgnoredSubdirectories>,
    ) -> Option<&Arc<scheduler::InputGroup>> {
        let address = Arc::as_ptr(main_ignored) as usize;
        let (known, group) = self
            .group
            .get_or_init(|| (address, self.as_group(main_ignored)));
        if *known != address {
            return None;
        }
        group.as_ref()
    }

    fn as_group(&self, main_ignored: &IgnoredSubdirectories) -> Option<Arc<scheduler::InputGroup>> {
        let occurrences = self.occurrences.as_ref()?;
        if occurrences
            .iter()
            .any(|occurrence| *occurrence != Occurrence::Kept)
        {
            return None;
        }
        let group = input_group(
            Path::new(""),
            false,
            self.artifacts.clone(),
            Vec::new(),
            main_ignored,
        );
        group.valid.then(|| Arc::new(group))
    }

    /// The run as a shared input group listed at `start` among an action's
    /// own inputs `own` ([`SharedInputs::group`]), listed exactly as
    /// planning lists the run there. When some own inputs before `start`
    /// are at execution paths of the run — the same artifacts at the same
    /// real paths (an interpreter that is both a PyCompile's executable and
    /// a file of the runtime run it lists) — planning keeps their first
    /// occurrences and drops the run's ([`Occurrence::SameReal`]), so the
    /// group is the run without those entries (memoized by the left-out
    /// positions). `None` when an own input after `start` is at one of the
    /// run's paths, one before it is there as another artifact or at
    /// another real path, or the run cannot be one group.
    fn group_beside(
        &self,
        own: &[Artifact],
        start: usize,
        main_ignored: &Arc<IgnoredSubdirectories>,
    ) -> Option<Arc<scheduler::InputGroup>> {
        use std::os::unix::ffi::OsStrExt;
        let start = start.min(own.len());
        if own[start..]
            .iter()
            .any(|artifact| self.first(artifact.exec.as_os_str().as_bytes()).is_some())
        {
            return None;
        }
        let mut left_out = Vec::new();
        for artifact in &own[..start] {
            if let Some(index) = self.first(artifact.exec.as_os_str().as_bytes()) {
                if later_occurrence(
                    (input_identity(artifact), artifact.real.as_path()),
                    &self.artifacts[index],
                ) != Some(Occurrence::SameReal)
                {
                    return None;
                }
                left_out.push(u32::try_from(index).ok()?);
            }
        }
        if left_out.is_empty() {
            return self.group(main_ignored).cloned();
        }
        left_out.sort_unstable();
        left_out.dedup();
        let address = Arc::as_ptr(main_ignored) as usize;
        let mut beside = self.beside.lock().unwrap_or_else(|e| e.into_inner());
        beside
            .entry((address, left_out))
            .or_insert_with_key(|(_, left_out)| {
                let occurrences = self.occurrences.as_ref()?;
                if occurrences
                    .iter()
                    .any(|occurrence| *occurrence != Occurrence::Kept)
                {
                    return None;
                }
                let artifacts = self
                    .artifacts
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| left_out.binary_search(&(*index as u32)).is_err())
                    .map(|(_, artifact)| artifact.clone())
                    .collect();
                let group = input_group(Path::new(""), false, artifacts, Vec::new(), main_ignored);
                group.valid.then(|| Arc::new(group))
            })
            .clone()
    }

    /// The namespace of the run's execution paths ([`SharedInputs::namespace`]).
    fn namespace(&self) -> &action::InputNamespace {
        self.namespace
            .as_ref()
            .or_else(|| self._files.namespace.get())
            .expect("a shared run's namespace is computed with it")
    }

    /// The index of the run's first input at execution path `exec`.
    fn first(&self, exec: &[u8]) -> Option<usize> {
        use std::os::unix::ffi::OsStrExt;
        let index = self.namespace().first_by_hash(exec)? as usize;
        (self.artifacts[index].exec.as_os_str().as_bytes() == exec).then_some(index)
    }

    /// Their namespace with their execution paths
    /// ([`action::validate_structure_with`]).
    fn validate(&self, action: &Action) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let path = |index: usize| self.artifacts[index].exec.as_os_str().as_bytes();
        action::validate_structure_with(
            action,
            &action::SharedPaths {
                namespace: self.namespace(),
                path: &path,
            },
        )
    }

    /// The shared inputs' part of [`scheduler::groups_apart`]: none of
    /// their execution paths is, contains or lies below a root of `groups`.
    fn apart_from(&self, groups: &[Arc<scheduler::InputGroup>]) -> bool {
        let mut apart = self.apart.lock().unwrap_or_else(|e| e.into_inner());
        groups.iter().all(|group| {
            *apart.entry(group.root.clone()).or_insert_with(|| {
                !self.artifacts.iter().any(|artifact| {
                    artifact.exec.starts_with(&group.root) || group.root.starts_with(&artifact.exec)
                })
            })
        })
    }

    /// [`input_occurrences`] of `inputs`, whose `start..` lists these
    /// shared inputs, from their own occurrences: `None` when it cannot
    /// tell without the full pass (an execution path shared with another
    /// artifact anywhere, or an earlier own input at a shared path with
    /// another real path), which then reports the error.
    fn occurrences(&self, inputs: &[Artifact], start: usize) -> Option<Vec<Occurrence>> {
        use std::os::unix::ffi::OsStrExt;
        let run = self.occurrences.as_ref()?;
        let end = start + self.artifacts.len();
        let mut occurrences = Vec::with_capacity(inputs.len());
        let mut before: crate::fast_hash::FxHashMap<&[u8], (InputIdentity<'_>, &Path)> =
            crate::fast_hash::FxHashMap::default();
        // Shared paths an earlier own input keeps: the run's first
        // occurrence of each becomes a later one.
        let mut overridden = Vec::new();
        for artifact in &inputs[..start] {
            let exec = artifact.exec.as_os_str().as_bytes();
            if let Some(known) = before.get(exec) {
                occurrences.push(later_occurrence(*known, artifact)?);
                continue;
            }
            before.insert(exec, (input_identity(artifact), artifact.real.as_path()));
            occurrences.push(Occurrence::Kept);
            if let Some(index) = self.first(exec) {
                let shared = &self.artifacts[index];
                if later_occurrence((input_identity(artifact), artifact.real.as_path()), shared)?
                    != Occurrence::SameReal
                {
                    // The run's later occurrences of the path would compare
                    // with another real path.
                    return None;
                }
                overridden.push(index);
            }
        }
        occurrences.extend_from_slice(run);
        for index in overridden {
            occurrences[start + index] = Occurrence::SameReal;
        }
        let mut after: crate::fast_hash::FxHashMap<&[u8], (InputIdentity<'_>, &Path)> =
            crate::fast_hash::FxHashMap::default();
        for artifact in &inputs[end..] {
            let exec = artifact.exec.as_os_str().as_bytes();
            let known = before.get(exec).copied().or_else(|| {
                self.first(exec).map(|index| {
                    let shared = &self.artifacts[index];
                    (input_identity(shared), shared.real.as_path())
                })
            });
            if let Some(known) = known.or_else(|| after.get(exec).copied()) {
                occurrences.push(later_occurrence(known, artifact)?);
                continue;
            }
            after.insert(exec, (input_identity(artifact), artifact.real.as_path()));
            occurrences.push(Occurrence::Kept);
        }
        Some(occurrences)
    }
}

/// The planning of [`plan_action`] over borrowed inputs, and whether it
/// dropped a source input that may change its source paths (a later
/// occurrence of an execution path at another real path, or a source
/// execroot planting leaves out). `shared`: `inputs[start..]` begins with
/// these shared inputs ([`SharedInputs`]), whose checks are reused.
fn plan_listed_action(
    mut action: Action,
    inputs: &[Artifact],
    main_ignored: &IgnoredSubdirectories,
    client_environment: &ClientEnvironment,
    listed: bool,
    shared: Option<(usize, &SharedInputs)>,
) -> Result<(PlannedAction, bool), String> {
    // The inherited values are resolved here, keyed and fixed for the
    // execution (ActionExecutionFunction.java:221-242 reads them per action).
    if !action.extra.inherited_environment.is_empty() {
        action.extra.client_environment = crate::action_env::ActionEnvironment::resolve_inherited(
            &action.extra.inherited_environment,
            client_environment.get_or_init(|| Arc::new(crate::action_env::client_environment())),
        );
    }
    if !listed {
        let checked = shared.is_some_and(|(start, shared)| {
            let end = start + shared.artifacts.len();
            list_artifacts(&mut action, inputs);
            action.inputs.drain(start..end);
            let valid = shared.validate(&action);
            debug_assert!(
                !valid || {
                    let mut full = action.clone();
                    list_artifacts(&mut full, inputs);
                    action::validate_structure(&full).is_ok()
                },
                "internal error: the shared-input validation of {} differs from the full one",
                action.id
            );
            valid
        });
        if !checked {
            list_artifacts(&mut action, inputs);
            action::validate_structure(&action)?;
        }
    }
    action.inputs.clear();
    // Inputs at one execution path must be one artifact without its owner
    // (Artifact.equalsWithoutOwner); later occurrences are dropped. A
    // source is identified by (path text, directory, owner), a generated
    // artifact by (path text, directory, producing action and index): two
    // targets' Artifacts of one shared action's output (crate::shared_actions)
    // are one input, as in Bazel's spawn input map. The fields are compared,
    // never the cached File: a staged tool runfile's `exec` is its
    // runfiles-tree destination (commit_custom_target), not the path its
    // File was computed from. Lookups only: dependencies and inputs keep the
    // declaration order. The execution paths passed validate_structure
    // (relative, normal, single separators): equal paths are equal bytes.
    let first = match shared.and_then(|(start, shared)| shared.occurrences(inputs, start)) {
        Some(occurrences) => {
            debug_assert_eq!(
                Ok(&occurrences),
                input_occurrences(inputs).as_ref(),
                "internal error: the shared-input occurrences of {} differ from the full ones",
                action.id
            );
            occurrences
        }
        None => input_occurrences(inputs)?,
    };
    let mut dependencies = Vec::new();
    // Whether the planned sources may differ from [`source_paths`] of
    // `inputs`: a source planting leaves out, or a later occurrence of a
    // source's execution path at another real path. A later occurrence at
    // the kept one's real path (an interpreter that is both a spawn's
    // executable and one of its runtime inputs) follows its first
    // occurrence (same identity, so a source too) in both lists.
    let mut dropped_source = false;
    for (artifact, first) in inputs.iter().zip(first) {
        if first != Occurrence::Kept {
            dropped_source |= first == Occurrence::Other && artifact.producer.is_none();
            continue;
        }
        // Constant-metadata inputs (N63) key without their digest
        // (crate::action::prepare).
        if artifact.constant_metadata {
            action
                .extra
                .constant_metadata
                .push(artifact.exec.to_path_buf());
        }
        if let Some((action_id, output_index)) = &artifact.producer {
            dependencies.push(Dependency {
                action_id: action_id.clone(),
                output_index: *output_index,
                destination: artifact.exec.clone(),
            });
        } else if planted(artifact, main_ignored) {
            action
                .inputs
                .push((artifact.real.clone(), artifact.exec.clone()));
        } else {
            dropped_source = true;
        }
    }
    // The input list was sized for every input, generated ones included,
    // and is kept for the rest of the build (MEM4).
    action.inputs.shrink_to_fit();
    dependencies.shrink_to_fit();
    Ok((PlannedAction::new(action, dependencies), dropped_source))
}

/// Load-time gates and pre-dependency gaps: native rules that loading
/// accepts but analysis does not model, package-default gaps, and declared
/// rule-level features (toolchains, exec groups, rule transitions, late-bound
/// defaults) fail explicitly before configuration conditions or dependencies
/// are visited; nothing is silently analyzed (docs/NATIVE_BUILD_RULES.md,
/// docs/CONFIGURATION.md).
fn native_analysis_gate(rule: &Rule) -> Result<(), String> {
    if let Some(error) = rule
        .native
        .as_ref()
        .and_then(|native| crate::native_rules::analysis_error(&rule.label, native))
    {
        // RuleContext errors carry the rule's location.
        return Err(located(rule.location.as_deref(), error));
    }
    // config_setting analysis is modelled (crate::config_setting),
    // alias/label_flag/label_setting forward to their actual,
    // constraint_setting/constraint_value/platform provide their platform
    // providers (crate::platforms), toolchain_type/toolchain their
    // toolchain providers (crate::toolchains) and test_suite its tests'
    // runfiles (TestSuite.create); the other native classes fail
    // explicitly.
    if let RuleKind::Native(kind) = rule.kind
        && !matches!(
            kind,
            "config_setting"
                | "alias"
                | "label_flag"
                | "label_setting"
                | "constraint_setting"
                | "constraint_value"
                | "platform"
                | "toolchain_type"
                | "toolchain"
                | "config_feature_flag"
                | "test_suite"
                | "java_plugins_flag_alias"
                | "genquery"
                | "starlark_doc_extract"
        )
    {
        return Err(format!(
            "{}: native rule {kind} analysis not implemented in the native profile",
            rule.label
        ));
    }
    if !rule.unanalyzed.is_empty() {
        return Err(format!(
            "{}: {} accepted at load time but not analyzed by the native profile: {}",
            rule.label,
            rule.kind.class_name(),
            rule.unanalyzed.join("; ")
        ));
    }
    Ok(())
}

fn custom_gap_error(rule: &Rule, gaps: &[String]) -> String {
    format!(
        "analysis of {}: declared rule features {}: {}",
        rule.label,
        crate::rule_declarations::NOT_ANALYZED,
        gaps.join("; ")
    )
}

/// Gaps of the configured (select-resolved) attribute values, evaluated
/// after attribute validation and before any dependency edge is followed:
/// edges with transitions, aspects or file/rule restrictions and unmodelled
/// attribute values fail explicitly at the edge.
fn resolved_value_gate(rule: &Rule) -> Result<(), String> {
    if let Some(native) = &rule.native
        && matches!(
            native.rule_class.as_str(),
            "filegroup"
                | "genrule"
                | "config_setting"
                | "alias"
                | "label_flag"
                | "label_setting"
                | "constraint_setting"
                | "constraint_value"
                | "platform"
                | "toolchain_type"
                | "toolchain"
                | "config_feature_flag"
                | "test_suite"
                | "java_plugins_flag_alias"
        )
    {
        let gaps = crate::native_rules::analysis_gaps(native);
        if !gaps.is_empty() {
            return Err(format!(
                "{}: {} accepted at load time but not analyzed by the native profile: {}",
                rule.label,
                rule.kind.class_name(),
                gaps.join("; ")
            ));
        }
    }
    if let Some(custom) = &rule.custom {
        let gaps = crate::custom_rule::value_gaps(custom);
        if !gaps.is_empty() {
            return Err(custom_gap_error(rule, &gaps));
        }
    }
    Ok(())
}

/// Artifact.joinExecPaths (actions/Artifact.java): exec paths joined with
/// a space, unescaped.
fn paths_string(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

/// CommandResolverContext.expandSingletonArtifact (GenRuleBase.java:391-400).
fn singleton(paths: &[PathBuf], variable: &str, kind: &str) -> Result<String, String> {
    match paths {
        [] => Err(format!("variable '{variable}' : no {kind}")),
        [path] => Ok(path.to_string_lossy().into_owned()),
        _ => Err(format!("variable '{variable}' : more than one {kind}")),
    }
}

/// The genrule command expansion (GenRuleBase.java:122-134): one
/// TemplateExpander pass (analysis/stringtemplate/TemplateExpander.java:55-177)
/// whose variables are CommandResolverContext.lookupVariable
/// (GenRuleBase.java:327-385: `SRCS`, `<`, `OUTS`, `@`, `RULEDIR`, `@D`)
/// before the configuration's Make variables (ConfigurationMakeVariableContext:
/// `--define`, the `toolchains`' and resolved toolchains' TemplateVariableInfo,
/// TARGET_CPU/COMPILATION_MODE/BINDIR/GENDIR), and whose functions are the
/// location functions with exec paths (LocationTemplateContext,
/// Expander.withExecLocationsNoSrcs). The outer error is a native failure
/// (the deferred target platform), the inner one an ExpansionException.
#[allow(clippy::too_many_arguments)]
fn expand_genrule_command(
    command: &str,
    srcs: &[PathBuf],
    outs: &[PathBuf],
    rule_dir: &Path,
    surface: &crate::ctx_surface::CtxSurface,
    locations: &crate::location_expander::LocationMap,
    parse: &dyn Fn(&str) -> Result<Label, String>,
) -> anyhow::Result<Result<String, String>> {
    let variable = |name: &str| -> anyhow::Result<Result<String, String>> {
        Ok(Ok(match name {
            "SRCS" => paths_string(srcs),
            "<" => return Ok(singleton(srcs, "$<", "input file")),
            "OUTS" => paths_string(outs),
            "@" => return Ok(singleton(outs, "$@", "output file")),
            "RULEDIR" => rule_dir.to_string_lossy().into_owned(),
            "@D" => match outs {
                [output] => output
                    .parent()
                    .map(|parent| parent.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                _ => rule_dir.to_string_lossy().into_owned(),
            },
            _ => return crate::ctx_surface::lookup_variable(surface, &[], name),
        }))
    };
    let function = |name: &str, param: &str| -> anyhow::Result<Result<String, String>> {
        Ok(
            crate::location_expander::apply(name, param, true, parse, locations)
                .unwrap_or_else(|| Err(format!("$({name}) not defined"))),
        )
    };
    crate::ctx_surface::expand_template_with(command, &variable, &function, 0)
}

/// The per-command package_group budget (docs/MEMORY.md, "Host preparation
/// budgets"): every package_group the command resolves is charged once —
/// its specifications, label and include edges — even when its resolution
/// is retried (a missing package restarts it; racing evaluator workers
/// resolve it concurrently).
#[derive(Clone, Debug, Default)]
pub(crate) struct GroupBudget {
    pub(crate) budget: HostBudget,
    charged: std::collections::BTreeSet<Label>,
}

impl GroupBudget {
    /// Charge `label`'s declaration unless it was charged already.
    pub(crate) fn charge_once(
        &mut self,
        label: &Label,
        definition: &crate::package_specification::GroupDefinition,
    ) -> Result<(), String> {
        if self.charged.contains(label) {
            return Ok(());
        }
        let budget = &mut self.budget;
        budget.node()?;
        definition.own_specs.charge(budget)?;
        for part in [&label.repository, &label.package, &label.name] {
            budget.string(part)?;
        }
        for edge in &definition.includes {
            budget.node()?;
            for part in [&edge.repository, &edge.package, &edge.name] {
                budget.string(part)?;
            }
        }
        self.charged.insert(label.clone());
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A delegation is flushed at the first flush after its owner's files
    /// are planned, as a pass over every pending one at each flush would:
    /// a flush with no owner inserted since the last pass skips the pass.
    #[test]
    fn delegations_are_flushed_once_their_owner_arrives() {
        let key = |name: &str| {
            ConfiguredTargetKey::new(
                Label::parse_canonical(&format!("//pkg:{name}")).unwrap(),
                crate::config_registry::no_config().id,
            )
        };
        let files = || Arc::new(vec![generated_out_txt()]);
        // `a` delegates to `b`, which delegates to `c`: `a` is pending
        // ahead of its owner's own delegation.
        let recorded: BTreeMap<_, _> = [(key("a"), key("b")), (key("b"), key("c"))]
            .into_iter()
            .collect();
        let mut state = ActionPlanning::default();
        flush_recorded_delegations(&recorded, &mut state);
        assert_eq!(state.delegations.len(), 2);
        assert!(state.delegated_keys.is_empty());
        // Neither an unrelated key nor nothing makes a pass.
        state.dry.insert(key("x"), files());
        assert!(!state.dry.arrived());
        flush_recorded_delegations(&recorded, &mut state);
        assert!(state.delegated_keys.is_empty());
        // `c` arrives: the pass flushes `b` (after it visited `a`), whose
        // insert is `a`'s owner arriving, flushed at the next flush.
        state.dry.insert(key("c"), files());
        flush_recorded_delegations(&recorded, &mut state);
        assert_eq!(std::mem::take(&mut state.delegated_keys), [key("b")]);
        assert!(state.dry.arrived());
        flush_recorded_delegations(&recorded, &mut state);
        assert_eq!(std::mem::take(&mut state.delegated_keys), [key("a")]);
        assert!(state.delegations.is_empty() && state.dry.watched() == 0);
        assert!(state.dry.contains_key(&key("a")) && state.dry.contains_key(&key("b")));
        // A delegation recorded once its owner is planned is flushed at once.
        let recorded: BTreeMap<_, _> = recorded.into_iter().chain([(key("d"), key("x"))]).collect();
        flush_recorded_delegations(&recorded, &mut state);
        assert_eq!(std::mem::take(&mut state.delegated_keys), [key("d")]);
    }

    /// The compute-boundary types are `Send` (review §1.7): P1 has no
    /// threads, but the snapshot must already admit P3's workers.
    #[test]
    fn compute_boundary_types_are_send() {
        compute_boundary_is_send();
    }

    fn generated_out_txt() -> Artifact {
        Artifact::new(
            PathBuf::from("bazel-out/k8-fastbuild/bin/pkg/out.txt"),
            PathBuf::from("bazel-out/k8-fastbuild/bin/pkg/out.txt"),
            Some(("//pkg:gen#genrule".into(), 0)),
            "//pkg:gen",
            false,
            false,
        )
    }

    /// P3 review item 2: a registration made by a target prepared ahead of
    /// its turn is invisible before that turn — to earlier turns and to
    /// targets prepared ahead of an earlier turn — and visible from it on;
    /// a turn registering the same File first makes it visible at once; a
    /// finished walk sees everything.
    #[test]
    fn artifact_registrations_ahead_of_their_turn_are_visible_from_it() {
        let artifact = generated_out_txt();
        let file = artifact.file.clone();
        let mut index = ArtifactIndex::default();
        index.at_turn(10);
        // Target 14 prepared ahead registers the File.
        let saved = index.stamp_ahead(14);
        register_artifact(&index, &file, &artifact);
        assert!(index.get(&file).is_some(), "the target sees its own");
        index.restore_stamp(saved);
        assert!(index.get(&file).is_none(), "turn 10: not yet");
        // Target 12 prepared ahead: before 14's turn.
        let saved = index.stamp_ahead(12);
        assert!(index.get(&file).is_none());
        index.restore_stamp(saved);
        // Target 16 prepared ahead: after it.
        let saved = index.stamp_ahead(16);
        assert!(index.get(&file).is_some());
        index.restore_stamp(saved);
        index.at_turn(13);
        assert!(index.get(&file).is_none());
        index.at_turn(14);
        assert!(index.get(&file).is_some());
        // A turn registering it before the ahead target's turn.
        let mut index = ArtifactIndex::default();
        index.at_turn(3);
        let saved = index.stamp_ahead(7);
        register_artifact(&index, &file, &artifact);
        index.restore_stamp(saved);
        index.at_turn(4);
        assert!(index.get(&file).is_none());
        register_artifact(&index, &file, &artifact);
        assert!(index.get(&file).is_some(), "registered at turn 4");
        index.at_turn(5);
        assert!(index.get(&file).is_some());
        // Outside a walk everything is visible.
        let mut index = ArtifactIndex::default();
        index.at_turn(1);
        let saved = index.stamp_ahead(9);
        register_artifact(&index, &file, &artifact);
        index.restore_stamp(saved);
        index.walk_done();
        assert!(index.get(&file).is_some());
    }

    /// T2 (docs/EVALUATOR.md §8, B1): a published result's provisional
    /// artifact is visible to later readers (recorded), not to its own
    /// entry's builds; the merge replaces it (a shared output's loser names
    /// the winner) and a read of the provisional one is then stale.
    #[test]
    fn provisional_artifacts_are_replaced_at_the_merge() {
        let canonical = generated_out_txt();
        let file = canonical.file.clone();
        let provisional = Artifact::new(
            canonical.real.to_path_buf(),
            canonical.exec.to_path_buf(),
            Some(("//pkg:loser#genrule".into(), 0)),
            "//pkg:gen",
            false,
            false,
        );
        let index = ConcurrentArtifactIndex::default();
        index.publish_provisional(file_hash(&file), &file, &provisional, 5);
        assert!(index.get(&file, 4).is_none(), "before its publisher");
        assert!(index.get(&file, 5).is_none(), "its own builds register it");
        let (read, stamp) = index.get_entry(&file, 9).expect("visible after it");
        assert_eq!(stamp, Some(5));
        let reads = vec![delta::ProvisionalRead {
            file: file.clone(),
            artifact: Some(read),
            stamp: 5,
        }];
        assert_eq!(
            delta::check_reads(&index, &reads, 9, false),
            delta::ReadsCheck::Pending(5)
        );
        assert_eq!(
            delta::check_reads(&index, &reads, 9, true),
            delta::ReadsCheck::Valid
        );
        // The publisher's merge (at its turn) registers the winner's.
        index.register(file_hash(&file), &file, &canonical, 5, 5, false);
        let (now, stamp) = index.get_entry(&file, 9).expect("canonical");
        assert!(same_artifact(&now, &canonical) && stamp.is_none());
        assert_eq!(
            delta::check_reads(&index, &reads, 9, false),
            delta::ReadsCheck::Stale
        );
        // A stale copy registered again (a view memo) is no violation.
        index.register(file_hash(&file), &file, &provisional, 9, 9, false);
        assert!(same_artifact(&index.get(&file, 9).unwrap(), &canonical));
        // A generated File read as missing is stale once an earlier entry
        // registers it.
        let other = Artifact::new(
            PathBuf::from("bazel-out/k8-fastbuild/bin/pkg/other.txt"),
            PathBuf::from("bazel-out/k8-fastbuild/bin/pkg/other.txt"),
            Some(("//pkg:other#genrule".into(), 0)),
            "//pkg:other",
            false,
            false,
        );
        let missing = vec![delta::ProvisionalRead {
            file: other.file.clone(),
            artifact: None,
            stamp: u32::MAX,
        }];
        assert_eq!(
            delta::check_reads(&index, &missing, 9, true),
            delta::ReadsCheck::Valid
        );
        index.register(file_hash(&other.file), &other.file, &other, 7, 7, false);
        assert_eq!(
            delta::check_reads(&index, &missing, 9, true),
            delta::ReadsCheck::Stale
        );
        // Registered by the reader itself (its own stamp): not a read.
        let index = ConcurrentArtifactIndex::default();
        index.register(file_hash(&other.file), &other.file, &other, 9, 9, false);
        assert_eq!(
            delta::check_reads(&index, &missing, 9, true),
            delta::ReadsCheck::Valid
        );
    }

    /// A loser's Artifact of one shared output (two same-path owners).
    fn loser_out_txt() -> Artifact {
        let canonical = generated_out_txt();
        Artifact::new(
            canonical.real.to_path_buf(),
            canonical.exec.to_path_buf(),
            Some(("//pkg:loser#genrule".into(), 0)),
            "//pkg:gen",
            false,
            false,
        )
    }

    fn source_s_txt() -> Artifact {
        Artifact::new(
            PathBuf::from("pkg/s.txt"),
            PathBuf::from("pkg/s.txt"),
            None,
            "//pkg:s.txt",
            false,
            false,
        )
    }

    /// T2 review: a source File read as missing is recorded and stale once
    /// an earlier entry's late publication makes it visible before the
    /// reader (a native rule's inputs published after a later entry
    /// prepared ahead registered the File: the publication lowers its
    /// stamp, as that entry's merge would).
    #[test]
    fn a_source_published_late_by_an_earlier_entry_is_visible_from_it() {
        let source = source_s_txt();
        let file = source.file.clone();
        let index = ConcurrentArtifactIndex::default();
        // X (plan index 9), prepared ahead, registers S first.
        index.register(file_hash(&file), &file, &source, 9, 9, true);
        assert!(index.get(&file, 5).is_none(), "invisible to R (5)");
        let missing = vec![delta::ProvisionalRead {
            file: file.clone(),
            artifact: None,
            stamp: u32::MAX,
        }];
        assert_eq!(
            delta::check_reads(&index, &missing, 5, true),
            delta::ReadsCheck::Valid
        );
        // D (plan index 3) publishes it late.
        index.publish_provisional(file_hash(&file), &file, &source, 3);
        assert!(index.get(&file, 5).is_some(), "visible from D on");
        assert_eq!(
            delta::check_reads(&index, &missing, 5, true),
            delta::ReadsCheck::Stale,
            "R's build read it as missing: rebuilt at its merge"
        );
    }

    /// T2 review: a missing read is stale when an entry just before the
    /// reader registered the File provisionally (not hidden by its
    /// provisional flag), and a read entry stamped at or after the reader
    /// (inherited from a memo a later entry filled) is not this reader's.
    #[test]
    fn reads_are_checked_against_the_readers_own_view() {
        let canonical = generated_out_txt();
        let file = canonical.file.clone();
        let index = ConcurrentArtifactIndex::default();
        index.publish_provisional(file_hash(&file), &file, &canonical, 4);
        let missing = vec![delta::ProvisionalRead {
            file: file.clone(),
            artifact: None,
            stamp: u32::MAX,
        }];
        assert_eq!(
            delta::check_reads(&index, &missing, 5, true),
            delta::ReadsCheck::Stale
        );
        let index = ConcurrentArtifactIndex::default();
        index.publish_provisional(file_hash(&file), &file, &canonical, 7);
        let inherited = vec![delta::ProvisionalRead {
            file: file.clone(),
            artifact: Some(canonical.clone()),
            stamp: 7,
        }];
        assert_eq!(
            delta::check_reads(&index, &inherited, 5, true),
            delta::ReadsCheck::Stale
        );
        assert_eq!(
            delta::check_reads(&index, &inherited, 9, true),
            delta::ReadsCheck::Valid
        );
    }

    /// T2 review: a worker prepare's registration (a dependency view's copy
    /// of a generated File) never makes a producer: a later sharer's
    /// published entry stays provisional at its own stamp, and a
    /// canonical later-stamped entry is not replaced by a stale copy; a
    /// source File's registration still makes it visible from the prepare.
    #[test]
    fn a_prepares_view_copy_never_chooses_a_producer() {
        let (winner, loser) = (generated_out_txt(), loser_out_txt());
        let file = winner.file.clone();
        // L (7), a later sharer, publishes its own action as producer;
        // an earlier prepare (3) registers that copy.
        let index = ConcurrentArtifactIndex::default();
        index.publish_provisional(file_hash(&file), &file, &loser, 7);
        index.register(file_hash(&file), &file, &loser, 3, 3, true);
        assert_eq!(
            index.current(&file).map(|(_, p, s)| (p, s)),
            Some((true, 7))
        );
        assert!(index.get(&file, 5).is_none());
        // A canonical entry merged ahead at 8 is kept against a stale copy.
        let index = ConcurrentArtifactIndex::default();
        index.register(file_hash(&file), &file, &winner, 8, 8, false);
        index.register(file_hash(&file), &file, &loser, 3, 3, true);
        let (now, provisional, stamp) = index.current(&file).unwrap();
        assert!(same_artifact(&now, &winner) && !provisional && stamp == 8);
        // The same artifact becomes visible from the prepare.
        index.register(file_hash(&file), &file, &winner, 3, 3, true);
        assert_eq!(index.current(&file).map(|(_, _, s)| s), Some(3));
        // A source File: one artifact whoever registers it.
        let source = source_s_txt();
        let index = ConcurrentArtifactIndex::default();
        index.publish_provisional(file_hash(&source.file), &source.file, &source, 7);
        index.register(file_hash(&source.file), &source.file, &source, 3, 3, true);
        assert_eq!(
            index.current(&source.file).map(|(_, p, s)| (p, s)),
            Some((false, 3))
        );
        // A generated File no result published: never registered by a
        // prepare (an internal error in debug builds).
        let index = ConcurrentArtifactIndex::default();
        let registered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            index.register(file_hash(&file), &file, &winner, 3, 3, true);
        }));
        assert_eq!(
            registered.is_err(),
            cfg!(debug_assertions) || verify_artifacts()
        );
        assert!(index.current(&file).is_none());
    }

    /// A later sharer's published artifact of a File an earlier entry
    /// registered (published ahead, then merged; or merged first) is the
    /// shared output's loser: its readers' prepares register copies of it,
    /// which are stale, not a second artifact (the frozen-all
    /// corpus_parity5 flake). The entry keeps the earlier one.
    #[test]
    fn a_later_sharers_published_copy_is_superseded() {
        let (winner, loser) = (generated_out_txt(), loser_out_txt());
        let file = winner.file.clone();
        for merged_first in [false, true] {
            let index = ConcurrentArtifactIndex::default();
            if !merged_first {
                index.publish_provisional(file_hash(&file), &file, &winner, 3);
            }
            index.register(file_hash(&file), &file, &winner, 3, 3, false);
            index.publish_provisional(file_hash(&file), &file, &loser, 6);
            // A reader's prepare registers the loser's copy (no panic in
            // debug builds), and the entry stays the winner's.
            index.register(file_hash(&file), &file, &loser, 7, 7, true);
            let (now, provisional, stamp) = index.current(&file).unwrap();
            assert!(same_artifact(&now, &winner) && !provisional && stamp == 3);
        }
        // Published ahead, the loser publishing before the winner's merge.
        let index = ConcurrentArtifactIndex::default();
        index.publish_provisional(file_hash(&file), &file, &winner, 3);
        index.publish_provisional(file_hash(&file), &file, &loser, 6);
        index.register(file_hash(&file), &file, &winner, 3, 3, false);
        index.register(file_hash(&file), &file, &loser, 7, 7, true);
        assert!(same_artifact(&index.current(&file).unwrap().0, &winner));
        // An earlier publisher is no loser: a different copy of it is
        // still checked against the merged entry.
        let index = ConcurrentArtifactIndex::default();
        index.register(file_hash(&file), &file, &winner, 8, 8, false);
        index.publish_provisional(file_hash(&file), &file, &loser, 2);
        let registered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            index.register(file_hash(&file), &file, &loser, 9, 9, true);
        }));
        assert_eq!(
            registered.is_err(),
            cfg!(debug_assertions) || verify_artifacts()
        );
    }

    /// T2 review: an entry left provisional after a walk is found.
    #[test]
    fn provisional_entries_left_after_the_merges_are_found() {
        let (winner, loser) = (generated_out_txt(), loser_out_txt());
        let file = winner.file.clone();
        let index = ConcurrentArtifactIndex::default();
        assert!(index.first_provisional(u32::MAX).is_none());
        index.publish_provisional(file_hash(&file), &file, &loser, 7);
        assert_eq!(
            index.first_provisional(u32::MAX),
            Some(("bazel-out/k8-fastbuild/bin/pkg/out.txt".to_owned(), 7))
        );
        index.register(file_hash(&file), &file, &winner, 7, 7, false);
        assert!(index.first_provisional(u32::MAX).is_none());
    }

    /// W1b registration invariant: a File keeps its first registration; an
    /// equal re-registration is a no-op.
    /// T1 (docs/EVALUATOR.md "T1: order coupling audit"): which action
    /// produces a shared output (the first owner's in plan order) must not
    /// reach providers or dependency views. They hold Files, never the
    /// engine's private Artifact, and a File names no producer: this
    /// destructures FileData without `..`, so a field added to it fails here
    /// and asks for the audit again.
    #[test]
    fn file_names_no_producer() {
        let file = File::new(crate::starlark_types::FileData {
            path: "bazel-out/k8-fastbuild/bin/a/b".into(),
            short_path: "a/b".into(),
            owner: "//a:b".into(),
            is_source: false,
            is_directory: false,
            is_symlink: false,
        });
        let crate::starlark_types::FileData {
            path,
            short_path,
            owner,
            is_source,
            is_directory,
            is_symlink,
        } = &*file;
        assert_eq!(
            (path.as_str(), short_path.as_str(), owner.as_str()),
            ("bazel-out/k8-fastbuild/bin/a/b", "a/b", "//a:b")
        );
        assert!(!is_source && !is_directory && !is_symlink);
        // Two owners' Artifacts of one shared output differ in their
        // producer only, and give the same File.
        let exec = PathBuf::from("bazel-out/k8-fastbuild/bin/a/b");
        let first = Artifact::new(
            exec.clone(),
            exec.clone(),
            Some(("//a:b#0".into(), 0)),
            "//a:b",
            false,
            false,
        );
        let second = Artifact::new(
            exec.clone(),
            exec,
            Some(("//a:b[0011aabb]#0".into(), 0)),
            "//a:b",
            false,
            false,
        );
        assert_eq!(first.file(), second.file());
    }

    #[test]
    fn register_artifact_keeps_one_artifact_per_file() {
        let artifact = generated_out_txt();
        let index = ArtifactIndex::default();
        register_artifact(&index, &artifact.file, &artifact);
        register_artifact(&index, &artifact.file, &artifact.clone());
        assert_eq!(index.len(), 1);
        assert!(same_artifact(
            &index.get(&artifact.file).unwrap(),
            &artifact
        ));
    }

    /// Re-registering a File with a different Artifact is an internal error
    /// (checked in debug builds, which the tests are).
    #[test]
    #[should_panic(expected = "re-registered with a different artifact")]
    fn register_artifact_rejects_a_second_artifact_for_a_file() {
        let artifact = generated_out_txt();
        let index = ArtifactIndex::default();
        register_artifact(&index, &artifact.file, &artifact);
        let mut other = artifact.clone();
        other.make_mut().producer = Some(("//pkg:other#0".into(), 0));
        register_artifact(&index, &artifact.file, &other);
    }

    /// A producer of `outputs` whose action (id `id`) writes `content`,
    /// owned by `owner` ([`OutputProducer::action`]'s fields).
    pub(super) fn writing_producer(
        owner: &str,
        id: &str,
        outputs: &[&str],
        content: &str,
    ) -> Arc<OutputProducer> {
        keyed_writing_producer(owner, id, outputs, content, true)
    }

    /// [`writing_producer`] of a shareable or unshareable action.
    fn keyed_writing_producer(
        owner: &str,
        id: &str,
        outputs: &[&str],
        content: &str,
        shareable: bool,
    ) -> Arc<OutputProducer> {
        let action = Action {
            id: id.to_owned(),
            outputs: outputs.iter().map(PathBuf::from).collect(),
            write: Some(crate::action::WriteAction {
                content: content.as_bytes().to_vec().into(),
                executable: false,
            }),
            ..Action::default()
        };
        let files = outputs
            .iter()
            .map(|path| {
                File::new(FileData {
                    path: (*path).to_owned(),
                    short_path: crate::label::generated_short_path(
                        crate::label::split_generated_root(path).unwrap().1,
                    ),
                    owner: owner.to_owned().into(),
                    is_source: false,
                    is_directory: false,
                    is_symlink: false,
                })
            })
            .collect::<Vec<_>>();
        let key = crate::shared_actions::ActionKey::of(
            &action,
            &crate::shared_actions::KeyedParts {
                inputs: &[],
                outputs: &files,
                runfiles_trees: &[],
                execution: crate::shared_actions::KeyedExecution::default(),
                deferred: false,
                build_info: false,
                input_memo: None,
                shareable,
            },
        );
        Arc::new(OutputProducer {
            owner: owner.to_owned(),
            label: None,
            action: Some((id.to_owned(), key)),
        })
    }

    /// Actions.canBeShared between owners (MapBasedActionGraph): an exact
    /// path whose producer has an equal key is that producer's action (its
    /// id is returned, nothing is registered); a different key, a different
    /// output list or a native producer is Bazel's conflict naming the
    /// attempted and the previous owner; a path below or above a produced
    /// one is Bazel's prefix conflict (the shorter path first).
    #[test]
    fn register_output_shares_equal_actions_and_reports_conflicts() {
        let x = "bazel-out/k8-fastbuild/bin/p/x";
        let y = "bazel-out/k8-fastbuild/bin/p/y";
        let mut producers = Producers::new();
        let first = writing_producer("//p:a", "//p:a#0", &[x, y], "same");
        for output in [x, y] {
            assert_eq!(
                register_output(&mut producers, Path::new(output), &first),
                Ok(None)
            );
        }
        let equal = writing_producer("//p:b", "//p:b#3", &[x, y], "same");
        for output in [x, y] {
            assert_eq!(
                register_output(&mut producers, Path::new(output), &equal),
                Ok(Some("//p:a#0".to_owned()))
            );
        }
        assert!(producers.values().all(|producer| producer.owner == "//p:a"));
        let conflict = "file 'p/x' is generated by these conflicting actions:\nLabel: //p:c, //p:a";
        for other in [
            writing_producer("//p:c", "//p:c#0", &[x, y], "other"),
            writing_producer("//p:c", "//p:c#0", &[x], "same"),
            OutputProducer::native("//p:c"),
        ] {
            assert_eq!(
                register_output(&mut producers, Path::new(x), &other),
                Err(conflict.to_owned())
            );
        }
        // An unshareable action (a C++ compile) never shares with another
        // owner's, not even an equal one of the same label (another
        // configuration with this output root); a later shareable one
        // conflicts with it too.
        let z = "bazel-out/k8-fastbuild/bin/p/z";
        let unshareable = keyed_writing_producer("//p:e", "//p:e#0", &[z], "same", false);
        assert_eq!(
            register_output(&mut producers, Path::new(z), &unshareable),
            Ok(None)
        );
        let conflict = "file 'p/z' is generated by these conflicting actions:\nLabel: //p:e";
        for other in [
            keyed_writing_producer("//p:e", "//p:e#1", &[z], "same", false),
            writing_producer("//p:e", "//p:e#1", &[z], "same"),
        ] {
            assert_eq!(
                register_output(&mut producers, Path::new(z), &other),
                Err(conflict.to_owned())
            );
        }
        let below = writing_producer("//p:d", "//p:d#0", &[], "same");
        let prefix = |prefix: &str, prefix_owner: &str, longer: &str, longer_owner: &str| {
            Err(format!(
                "One of the output paths '{prefix}' (belonging to {prefix_owner}) and '{longer}' (belonging to {longer_owner}) is a prefix of the other. These actions cannot be simultaneously present; please rename one of the output files or build just one of them"
            ))
        };
        assert_eq!(
            register_output(
                &mut producers,
                Path::new("bazel-out/k8-fastbuild/bin/p/x/z"),
                &below
            ),
            prefix(
                "bazel-out/k8-fastbuild/bin/p/x",
                "//p:a",
                "bazel-out/k8-fastbuild/bin/p/x/z",
                "//p:d"
            )
        );
        assert_eq!(
            register_output(
                &mut producers,
                Path::new("bazel-out/k8-fastbuild/bin/p"),
                &below
            ),
            prefix(
                "bazel-out/k8-fastbuild/bin/p",
                "//p:d",
                "bazel-out/k8-fastbuild/bin/p/x",
                "//p:a"
            )
        );
        assert_eq!(producers.len(), 3);
    }

    /// A partial share (an equal producer of a later output but not of the
    /// first) would plan no node for the action and leave its first output
    /// without one: an internal error in every build, not a debug_assert.
    #[test]
    fn a_partial_share_is_an_internal_error() {
        let x = "bazel-out/k8-fastbuild/bin/p/x";
        let y = "bazel-out/k8-fastbuild/bin/p/y";
        // //p:a's equal action registered only for `y` (a state the key
        // rules out: it covers every output).
        let mut producers = Producers::new();
        let earlier = writing_producer("//p:a", "//p:a#0", &[x, y], "same");
        assert_eq!(
            register_output(&mut producers, Path::new(y), &earlier),
            Ok(None)
        );
        let key = earlier.action.as_ref().unwrap().1;
        let outputs = [x, y]
            .iter()
            .map(|path| {
                File::new(FileData {
                    path: (*path).to_owned(),
                    short_path: crate::label::split_generated_root(path)
                        .unwrap()
                        .1
                        .to_owned(),
                    owner: "//p:b".to_owned().into(),
                    is_source: false,
                    is_directory: false,
                    is_symlink: false,
                })
            })
            .collect::<Vec<_>>();
        let registered = crate::analysis_runtime::RegisteredAction {
            action: Action {
                id: "//p:b#0".to_owned(),
                outputs: outputs
                    .iter()
                    .map(|file| PathBuf::from(&file.path))
                    .collect(),
                ..Action::default()
            },
            inputs: Vec::new(),
            input_memo: None,
            starlark_inputs: None,
            outputs,
            deferred: None,
            exec_group: crate::exec_groups::DEFAULT_EXEC_GROUP_NAME.to_owned(),
            runfiles_trees: Vec::new(),
            build_info: None,
            key,
            repo_mapping: None,
            constant_metadata: Vec::new(),
        };
        let error = register_action_outputs(
            std::slice::from_ref(&registered),
            ("//p:b", "//p:b"),
            &mut producers,
            &mut ArtifactIndex::default(),
            &mut Declared::default(),
            crate::configuration::Configuration::default().id,
            |_| false,
        )
        .unwrap_err();
        assert_eq!(
            error,
            "internal error: action //p:b#0 of //p:b: output bazel-out/k8-fastbuild/bin/p/y would be //p:a#0's and its first output its own (a shared action shares every output; docs/SHAREABLE_ARTIFACTS.md)"
        );
    }

    /// Review F2 of d2fd11c: a generated File's short path is its
    /// root-relative path with a leading `external` as `..`, whoever owns
    /// it, so a main-repository rule's shareable artifact below `external/`
    /// is the same File as the engine's Artifact of it; sources keep the
    /// owner rule.
    #[test]
    fn generated_short_paths_do_not_depend_on_the_owner() {
        let generated = |exec: &str, owner: &str| {
            let exec = PathBuf::from(exec);
            Artifact::new(
                exec.clone(),
                exec,
                Some(("action#0".into(), 0)),
                owner,
                false,
                false,
            )
            .file()
        };
        let below = "bazel-out/k8-fastbuild/bin/external/somerepo/x.txt";
        for owner in ["//test:producer", "@@dep+//p:producer"] {
            let file = generated(below, owner);
            assert_eq!(file.short_path, "../somerepo/x.txt", "{owner}");
            assert!(!file.is_source);
        }
        assert_eq!(
            generated("bazel-out/k8-opt-exec/bin/test/x.txt", "//test:producer").short_path,
            "test/x.txt"
        );
        // The File a rule declares (Label::generated_short_path: declare_kind
        // and the predeclared outputs) is the one its Artifact computes, also
        // in a main-repository package below external/.
        let output = Label::parse("//external/dep:out.txt", "").unwrap();
        let exec = output.generated_exec_path(crate::label::GENERATED_EXEC_ROOT);
        let declared = File::new(FileData {
            is_directory: false,
            is_symlink: false,
            path: exec.to_string_lossy().into_owned(),
            short_path: output.generated_short_path(),
            owner: "//external/dep:rule".into(),
            is_source: false,
        });
        assert_eq!(
            generated(&declared.path, &declared.owner),
            declared,
            "a main-repository package below external/"
        );
        let source = Artifact::new(
            PathBuf::from("/root/external/dep/in"),
            PathBuf::from("external/dep/in"),
            None,
            "//external/dep:in",
            false,
            false,
        );
        assert_eq!(source.file().short_path, "external/dep/in");
    }

    /// A committed output whose declared File differs from its Artifact's
    /// File is an internal error (checked in debug builds, which the tests
    /// are), never two Files for one artifact.
    #[test]
    #[should_panic(expected = "differs from its artifact's File")]
    fn a_declared_file_differing_from_its_artifact_is_an_internal_error() {
        let exec = PathBuf::from("bazel-out/k8-fastbuild/bin/external/somerepo/x.txt");
        let artifact = Artifact::new(
            exec.clone(),
            exec,
            Some(("//test:producer#0".into(), 0)),
            "//test:producer",
            false,
            false,
        );
        let mut declared = artifact.file();
        verify_declared_file(&declared, &artifact);
        // The pre-F2 owner-dependent short path of the engine's File.
        declared.make_mut().short_path = "external/somerepo/x.txt".into();
        verify_declared_file(&declared, &artifact);
    }

    /// An index miss stays a miss (`None`: the caller reports its `... has no
    /// declared artifact ...` error where the File is used) — except for a
    /// workspace status File, which the lookup that reaches it registers
    /// (both status files; the bare artifacts under --nobuild, which plans
    /// no status action), so it resolves whichever lookup comes first.
    #[test]
    fn indexed_artifact_registers_only_the_workspace_status_files_on_a_miss() {
        let mut engine = Engine::new(PathBuf::new());
        engine.set_execute_build(false);
        let mut index = ArtifactIndex::default();
        let mut plan = None;
        let (mut nodes, mut producers) = (lowering::PlannedNodes::default(), Producers::default());
        let (client, status) = (std::sync::OnceLock::new(), std::sync::OnceLock::new());
        let mut lookup = |file: &File, index: &mut ArtifactIndex| {
            engine
                .indexed_artifact(
                    file,
                    index,
                    &mut plan,
                    &mut nodes,
                    &mut producers,
                    &client,
                    &status,
                )
                .unwrap()
        };
        let generated = generated_out_txt();
        assert!(lookup(&generated.file(), &mut index).is_none());
        assert!(index.is_empty());
        register_artifact(&index, &generated.file, &generated);
        assert!(same_artifact(
            &lookup(&generated.file(), &mut index).unwrap(),
            &generated
        ));
        let volatile = crate::analysis_runtime::workspace_status_file("volatile-status.txt");
        let artifact = lookup(&volatile, &mut index).unwrap();
        assert_eq!(artifact.real, Path::new("bazel-out/volatile-status.txt"));
        assert!(artifact.producer.is_none() && artifact.constant_metadata);
        // The bare artifact's File is the status File itself.
        assert_eq!(artifact.file, volatile);
        let stable = crate::analysis_runtime::workspace_status_file("stable-status.txt");
        assert!(index.contains_key(&stable) && index.len() == 3);
        assert!(nodes.is_empty() && producers.len() == 0);
    }

    /// The workspace status artifacts carry the status Files ctx.info_file
    /// and ctx.version_file hold (short_path `<name>`, derived, no owner,
    /// root `bazel-out`) — bare under --nobuild, planned when the build
    /// executes, also when the status computation failed — so a status file
    /// a consumer reaches through a dependency's files (the view's Artifact
    /// Files) equals its own, as in Bazel (tests/artifact_identity.rs
    /// `status_files_of_a_dependency_are_the_consumers_own`). They used to
    /// compute `bazel-out/<name>` as the short path, and a source File
    /// without a producer.
    #[test]
    fn workspace_status_artifacts_carry_the_status_files() {
        for (execute_build, embed_label) in [(false, ""), (true, ""), (true, "two\nlines")] {
            let mut engine = Engine::new(PathBuf::new());
            engine.set_execute_build(execute_build);
            engine.set_workspace_status(crate::workspace_status::WorkspaceStatusOptions {
                command: String::new(),
                embed_label: embed_label.to_owned(),
            });
            let index = ArtifactIndex::default();
            let (mut nodes, mut producers) =
                (lowering::PlannedNodes::default(), Producers::default());
            let (client, status) = (std::sync::OnceLock::new(), std::sync::OnceLock::new());
            let planned = engine
                .ensure_workspace_status(
                    &mut None,
                    &mut nodes,
                    &mut producers,
                    &client,
                    &status,
                    &index,
                )
                .unwrap();
            // No status node under --nobuild; when executing, the two
            // placeholders (L2-W4) whatever the status: the planned
            // request's finalize writes the status into them or lays a
            // failed computation out (ONE failing #volatile node,
            // crate::request), not planning.
            assert_eq!(nodes.len(), if execute_build { 2 } else { 0 });
            assert!(nodes.iter().all(|node| matches!(
                node.action.extra.transform,
                Some(crate::action::Transform::WorkspaceStatus { .. })
            )));
            for ((name, id), artifact) in [
                ("stable-status.txt", crate::request::STABLE_STATUS_ID),
                ("volatile-status.txt", crate::request::VOLATILE_STATUS_ID),
            ]
            .into_iter()
            .zip(&planned)
            {
                let file = crate::analysis_runtime::workspace_status_file(name);
                assert_eq!(artifact.file, file, "{name}, executing: {execute_build}");
                assert_eq!((file.short_path.as_str(), file.is_source), (name, false));
                assert_eq!(artifact.exec, Path::new(&file.path));
                assert_eq!(
                    artifact.producer,
                    execute_build.then(|| (id.into(), 0)),
                    "{name}, status label {embed_label:?}"
                );
                assert!(same_artifact(&index.get(&file).unwrap(), artifact));
            }
            assert_eq!(index.len(), 2);
        }
    }

    /// A memoized dependency view of `//pkg:dep` holding `providers`, and
    /// its key (the BAZEL_RS_VERIFY_VIEWS tests).
    fn view_with(
        providers: BTreeMap<String, starlark::values::OwnedFrozenValue>,
    ) -> (ConfiguredTargetKey, DependencyTarget) {
        let runfiles = Arc::new(crate::runfiles::TargetRunfiles::default());
        let identity = Arc::new(analysis::dependency_target_data(
            "//pkg:dep",
            "//pkg:dep",
            &[],
            false,
            true,
            false,
            false,
            &providers,
            &[],
            &runfiles,
        ));
        let key = ConfiguredTargetKey::new(
            Label::parse("//pkg:dep", "").unwrap(),
            crate::configuration::Configuration::default().id,
        );
        let view = DependencyTarget::new(analysis::DependencyView {
            label: "//pkg:dep".into(),
            files: Vec::new(),
            is_source: false,
            is_rule: true,
            is_package_group: false,
            is_filegroup: false,
            providers,
            provider_keys: Vec::new(),
            runfiles,
            rule_class: Some("dep".into()),
            identity,
        });
        (key, view)
    }

    /// BAZEL_RS_VERIFY_VIEWS compares provider values, not only ids: the
    /// same instances pass, and so does a framework OutputGroupInfo a view
    /// build synthesizes afresh with the same repr (an output file's
    /// `_validation` group).
    #[test]
    fn verify_view_accepts_the_same_provider_values() {
        let set = crate::starlark_types::Depset::from_files(vec![generated_out_txt().file()]);
        let committed = crate::instrumented_files::frozen(
            crate::instrumented_files::Builder::default().build(),
        )
        .unwrap();
        let (key, memoized) = view_with(BTreeMap::from([
            ("//pkg:defs.bzl%Info".to_owned(), committed),
            (
                crate::output_group_info::PROVIDER_ID.to_owned(),
                crate::output_group_info::freeze_validation(set.clone()).unwrap(),
            ),
        ]));
        verify_view(&key, &memoized, Ok(memoized.clone()));
        let mut rebuilt = memoized.clone();
        rebuilt.providers.insert(
            crate::output_group_info::PROVIDER_ID.to_owned(),
            crate::output_group_info::freeze_validation(set).unwrap(),
        );
        verify_view(&key, &memoized, Ok(rebuilt));
    }

    /// A committed provider whose value changed under the same id makes the
    /// memoized view stale.
    #[test]
    #[should_panic(expected = "is stale: provider //pkg:defs.bzl%Info differs")]
    fn verify_view_rejects_a_changed_provider_value() {
        let (key, memoized) = view_with(BTreeMap::from([(
            "//pkg:defs.bzl%Info".to_owned(),
            crate::instrumented_files::frozen(
                crate::instrumented_files::Builder::default().build(),
            )
            .unwrap(),
        )]));
        let mut rebuilt = memoized.clone();
        rebuilt.providers.insert(
            "//pkg:defs.bzl%Info".to_owned(),
            crate::instrumented_files::frozen(
                crate::instrumented_files::Builder::default().build(),
            )
            .unwrap(),
        );
        verify_view(&key, &memoized, Ok(rebuilt));
    }

    #[test]
    fn recursive_package_order_lists_subpackages_first() {
        let mut packages = vec!["tc", "tc/b", "tc/a", "tc/a/deep", "tc/a-b", "tc/B"];
        packages.sort_by(|a, b| subpackages_first(a, b));
        assert_eq!(
            packages,
            ["tc/B", "tc/a/deep", "tc/a", "tc/a-b", "tc/b", "tc"]
        );
        let mut root = vec!["", "x", "a/b", "a"];
        root.sort_by(|a, b| subpackages_first(a, b));
        assert_eq!(root, ["a/b", "a", "x", ""]);
    }

    #[test]
    fn english_lists_follow_string_util() {
        assert_eq!(join_english_list::<&str>(&[], "or"), "nothing");
        assert_eq!(join_english_list(&["a"], "or"), "a");
        assert_eq!(join_english_list(&["a", "b"], "and"), "a and b");
        assert_eq!(join_english_list(&["a", "b", "c"], "or"), "a, b, or c");
    }

    #[test]
    fn alias_descriptions_follow_alias_provider() {
        let label = |text: &str| Label::parse_canonical(text).unwrap();
        assert_eq!(
            describe_with_aliases(&[], &label("//p:x"), "target"),
            "target '//p:x'"
        );
        assert_eq!(
            describe_with_aliases(&[label("//a:a")], &label("@@r+//p:x"), "source file"),
            "alias '//a:a' referring to source file '@@r+//p:x'"
        );
        assert_eq!(
            describe_with_aliases(
                &[label("//a:a"), label("//a:b"), label("//a:c")],
                &label("//p:x"),
                "target"
            ),
            "alias '//a:a' referring to target '//p:x' through '//a:b' -> '//a:c'"
        );
    }

    #[test]
    fn only_main_repository_sources_below_ignored_top_level_entries_are_unplanted() {
        let ignored = IgnoredSubdirectories::new(
            vec!["pkg".into(), "src/ts/node_modules".into()],
            vec!["**/node_modules".into()],
        );
        let source = |exec: &str, owner: &str| {
            Artifact::new(
                PathBuf::from("/ws").join(exec),
                PathBuf::from(exec),
                None,
                owner,
                false,
                false,
            )
        };
        for (artifact, expected) in [
            (source("node_modules/b.txt", "//:node_modules/b.txt"), false),
            (source("pkg/sub/c.txt", "//pkg/sub:c.txt"), false),
            (source("pkgs/c.txt", "//pkgs:c.txt"), true),
            // Nested ignored directories hang below a planted top-level entry.
            (
                source("src/ts/node_modules/x.js", "//src/ts:node_modules/x.js"),
                true,
            ),
            (
                source("external/ext+/node_modules/x", "@@ext+//:node_modules/x"),
                true,
            ),
            (
                Artifact::new(
                    PathBuf::from("/ws").join("node_modules/o.txt"),
                    PathBuf::from("node_modules/o.txt"),
                    Some(("//:gen".into(), 0)),
                    "//:gen",
                    false,
                    false,
                ),
                true,
            ),
        ] {
            assert_eq!(
                planted(&artifact, &ignored),
                expected,
                "{:?}",
                artifact.exec
            );
        }
        assert!(!planted(
            &source("a.txt", "//:a.txt"),
            &IgnoredSubdirectories::new(vec![String::new()], Vec::new())
        ));
    }
    use crate::package::MacroOwner;
    use crate::visibility::Visibility;

    fn test_label(text: &str) -> Label {
        Label::parse_canonical(text).unwrap()
    }

    fn test_rule(label: &str, owner: Option<(&str, &str)>) -> Rule {
        Rule {
            label: test_label(label),
            kind: RuleKind::Filegroup,
            srcs: Vec::new(),
            outs: Vec::new(),
            cmd: None,
            visibility: Visibility::Private,
            custom: None,
            macro_owner: owner.map(|(definition, name)| MacroOwner {
                definition_package: test_label(definition).package_id(),
                name: name.into(),
                attribute_labels: Arc::default(),
                parent: None,
                finalizer: false,
            }),
            native: None,
            unanalyzed: Vec::new(),
            package_metadata: Vec::new(),
            location: None,
            explicit_visibility: false,
            call_stack: Arc::from([]),
            generator: None,
        }
    }

    // Isolate analysis policy from macro evaluation: these are the same owned
    // declaration snapshots that package evaluation hands to the engine.
    fn test_engine(root: PathBuf, rules: Vec<Rule>) -> Engine {
        let mut engine = Engine::new(root);
        for rule in rules {
            for out in &rule.outs {
                engine.generated.insert(
                    rule.label.with_name(out).unwrap(),
                    (rule.label.clone(), out.clone()),
                );
            }
            let package =
                Arc::make_mut(engine.packages.entry(rule.label.package_id()).or_default());
            if let Some(owner) = &rule.macro_owner {
                package.macro_names.insert(owner.name.clone());
            }
            package.rules.insert(rule.label.clone(), Arc::new(rule));
        }
        engine
    }

    /// CommonPrerequisiteValidator's visibility text (test rules have no location).
    fn assert_not_visible(error: &str, dependency: &str, consumer: &str, source: bool) {
        let suffix = if source {
            ". To set the visibility of that source file target, use the exports_files() function"
        } else {
            ""
        };
        // The rule error's ConfiguredValueCreationException event follows
        // it (B106, genuine 9.3.1 capture tests/fixtures/fatal_console).
        let (error, event) = error
            .split_once(&format!("\nAnalysis of target '{consumer}' (config: "))
            .unwrap_or_else(|| panic!("no configured failure event: {error}"));
        assert!(event.ends_with(") failed"), "{event}");
        assert_eq!(
            error,
            format!(
                "in filegroup rule {consumer}: Visibility error:\ntarget '{dependency}' is not visible from\ntarget '{consumer}'\nRecommendation: modify the visibility declaration if you think the dependency is legitimate. For more info see https://bazel.build/concepts/visibility{suffix}"
            )
        );
    }

    fn analyze_roots(engine: &mut Engine, roots: &[&str]) -> Result<Vec<Rule>, String> {
        let mut done = ConfiguredNodes::default();
        let mut plan = Plan::new();
        let top = engine.configurations.top();
        for root in roots {
            engine.analyze(
                &test_label(root),
                top,
                &mut Vec::new(),
                &mut done,
                &mut plan,
            )?;
        }
        Ok(plan
            .into_iter()
            .map(|(_, rule)| Arc::unwrap_or_clone(rule))
            .collect())
    }

    #[test]
    fn package_group_budget_charges_each_group_once() {
        // A restarted or racing resolution of the same package_group is not
        // charged again; another group is.
        let rule = group("//g:g", &["//a/..."], &["//g:h"]);
        let other = group("//g:h", &["//b/..."], &[]);
        let definition = |rule: &Rule| match &rule.kind {
            RuleKind::PackageGroup(definition) => Arc::clone(definition),
            _ => unreachable!(),
        };
        let mut budget = GroupBudget::default();
        budget.charge_once(&rule.label, &definition(&rule)).unwrap();
        let once = format!("{:?}", budget.budget);
        for _ in 0..3 {
            budget.charge_once(&rule.label, &definition(&rule)).unwrap();
        }
        assert_eq!(format!("{:?}", budget.budget), once);
        budget
            .charge_once(&other.label, &definition(&other))
            .unwrap();
        assert_ne!(format!("{:?}", budget.budget), once);
    }

    fn group(label: &str, specs: &[&str], includes: &[&str]) -> Rule {
        let mut rule = test_rule(label, None);
        rule.kind = RuleKind::PackageGroup(Arc::new(package_specification::GroupDefinition {
            own_specs: package_specification::parse_specs(
                &specs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                &rule.label.package_id(),
                &RepositorySet::new(PathBuf::new()),
            )
            .unwrap(),
            includes: includes.iter().map(|s| test_label(s)).collect(),
        }));
        rule.visibility = Visibility::Public;
        rule
    }

    #[test]
    fn package_group_cached_diamond_keeps_independent_exclusions_and_identity() {
        let mut engine = test_engine(
            PathBuf::new(),
            vec![
                group("//g:leaf", &["//foo/private"], &[]),
                group("//g:left", &["//foo/...", "-//foo/private"], &["//g:leaf"]),
                group("//g:right", &["//other"], &["//g:leaf"]),
                group("//g:root", &[], &["//g:left", "//g:right", "//g:left"]),
            ],
        );
        let root = engine
            .resolve_group(&test_label("//g:root"), &mut Vec::new())
            .unwrap();
        assert_eq!(engine.group_nodes.len(), 4);
        for member in ["//foo/private:x", "//foo/public:x", "//other:x"] {
            assert!(root.contains(&test_label(member).package_id()));
        }
        assert!(!root.contains(&test_label("//foobar:x").package_id()));
        let left = engine
            .resolve_group(&test_label("//g:left"), &mut Vec::new())
            .unwrap();
        let right = engine
            .resolve_group(&test_label("//g:right"), &mut Vec::new())
            .unwrap();
        assert!(!Arc::ptr_eq(&left, &right));
        assert!(left.contains(&test_label("//foo/public:x").package_id()));
        assert!(!right.contains(&test_label("//foo/public:x").package_id()));
        assert!(Arc::ptr_eq(
            &root,
            &engine
                .resolve_group(&test_label("//g:root"), &mut Vec::new())
                .unwrap()
        ));
    }

    #[test]
    fn package_group_large_shared_declarations_and_cached_edges_never_copy_payloads() {
        let leaf_label = test_label("//g:leaf");
        let root_label = test_label("//g:root");
        let large_package = format!("//{}", "p".repeat(512 * 1024));
        let leaf = group("//g:leaf", &[&large_package], &[]);
        let mut root = group("//g:root", &[], &[]);
        let RuleKind::PackageGroup(definition) = &mut root.kind else {
            unreachable!()
        };
        const EDGES: usize = 4096;
        Arc::get_mut(definition).unwrap().includes = vec![leaf_label.clone(); EDGES];
        let mut engine = test_engine(PathBuf::new(), vec![leaf, root]);
        let RuleKind::PackageGroup(declaration) =
            &engine.packages[&leaf_label.package_id()][&leaf_label].kind
        else {
            unreachable!()
        };
        let declaration = Arc::clone(declaration);
        let Target::Rule(first) = engine.target(&leaf_label).unwrap() else {
            unreachable!()
        };
        let RuleKind::PackageGroup(first) = &first.kind else {
            unreachable!()
        };
        let first = Arc::clone(first);
        assert!(Arc::ptr_eq(&declaration, &first));
        for _ in 0..128 {
            let Target::Rule(next) = engine.target(&leaf_label).unwrap() else {
                unreachable!()
            };
            let RuleKind::PackageGroup(next) = &next.kind else {
                unreachable!()
            };
            assert!(Arc::ptr_eq(&first, next));
        }
        // GroupDefinition deliberately has no Clone implementation: every
        // generic Target/Rule snapshot above must share the declaration payload.
        let declaration_owners = Arc::strong_count(&declaration);
        let leaf_node = engine.resolve_group(&leaf_label, &mut Vec::new()).unwrap();
        let root_node = engine.resolve_group(&root_label, &mut Vec::new()).unwrap();
        assert_eq!(engine.group_nodes.len(), 2);
        assert_eq!(Arc::strong_count(&leaf_node), EDGES + 2);
        assert_eq!(Arc::strong_count(&declaration), declaration_owners);
        assert!(root_node.contains(&test_label(&format!("{large_package}:x")).package_id()));

        // Once the engine's cumulative node budget is exhausted, both cached
        // resolutions must still succeed without charging or copying payloads.
        while engine.group_budget.budget.node().is_ok() {}
        for _ in 0..128 {
            assert!(Arc::ptr_eq(
                &leaf_node,
                &engine.resolve_group(&leaf_label, &mut Vec::new()).unwrap()
            ));
            assert!(Arc::ptr_eq(
                &root_node,
                &engine.resolve_group(&root_label, &mut Vec::new()).unwrap()
            ));
        }
        assert_eq!(Arc::strong_count(&declaration), declaration_owners);
        assert_eq!(Arc::strong_count(&leaf_node), EDGES + 2);
    }

    #[test]
    fn package_group_cached_height_rejects_257_path_nodes_child_first() {
        let mut rules = vec![group("//g:n0", &[], &[])];
        for n in 1..=256 {
            rules.push(group(
                &format!("//g:n{n}"),
                &[],
                &[&format!("//g:n{}", n - 1)],
            ));
        }
        let mut engine = test_engine(PathBuf::new(), rules);
        for n in 0..256 {
            engine
                .resolve_group(&test_label(&format!("//g:n{n}")), &mut Vec::new())
                .unwrap();
        }
        let error = engine
            .resolve_group(&test_label("//g:n256"), &mut Vec::new())
            .unwrap_err();
        assert!(error.contains("depth limit 256"), "{error}");
        assert_eq!(engine.group_nodes.len(), 256);
        assert!(!engine.group_nodes.contains_key(&test_label("//g:n256")));
    }

    #[test]
    fn package_group_edge_budget_precedes_allocation_and_cache_publication() {
        let mut huge = group("//g:huge", &[], &[]);
        let RuleKind::PackageGroup(definition) = &mut huge.kind else {
            unreachable!()
        };
        Arc::get_mut(definition).unwrap().includes = vec![test_label("//g:leaf"); 100_001];
        let mut engine = test_engine(PathBuf::new(), vec![huge, group("//g:leaf", &[], &[])]);
        let error = engine
            .resolve_group(&test_label("//g:huge"), &mut Vec::new())
            .unwrap_err();
        assert!(
            error.contains("host preparation") && error.contains("limit"),
            "{error}"
        );
        assert!(engine.group_nodes.is_empty());

        // Distinct successfully published nodes share one engine-wide budget.
        let long_package = format!("//{}", "p".repeat(1024 * 1024));
        let rules = (0..9)
            .map(|n| group(&format!("//g:n{n}"), &[&long_package], &[]))
            .collect();
        let mut engine = test_engine(PathBuf::new(), rules);
        for n in 0..7 {
            engine
                .resolve_group(&test_label(&format!("//g:n{n}")), &mut Vec::new())
                .unwrap();
        }
        assert!(
            engine
                .resolve_group(&test_label("//g:n7"), &mut Vec::new())
                .unwrap_err()
                .contains("byte limit")
        );
        assert_eq!(engine.group_nodes.len(), 7);
        // Cached hits require no new persistent allocation budget.
        assert!(
            engine
                .resolve_group(&test_label("//g:n0"), &mut Vec::new())
                .is_ok()
        );
    }

    #[test]
    fn package_group_query_excludes_nonrules_and_includes_never_declare_files() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "");
        f.write("app/data", "not an implicit source");
        f.write(
            "app/BUILD",
            "package_group(name='g', includes=[':data'])\nfilegroup(name='ordinary')",
        );
        let mut engine = Engine::new(f.0.clone());
        for pattern in ["//app:all", "//app/..."] {
            assert_eq!(
                engine.select(&[pattern.into()], "").unwrap(),
                vec![test_label("//app:ordinary")]
            );
        }
        assert_eq!(
            engine.select(&["//app:g".into()], "").unwrap(),
            vec![test_label("//app:g")]
        );
        assert!(
            engine
                .select(&["//app:data".into()], "")
                .unwrap_err()
                .contains("not declared")
        );
        assert!(
            engine
                .build(&[test_label("//app:g")], &f.0.join("cache"))
                .unwrap_err()
                .contains("not declared")
        );
        assert!(!f.0.join("cache").exists());
    }

    #[test]
    fn package_group_visibility_validates_roots_sources_and_all_refs_before_grants() {
        let f = Fixture::new();
        f.write("app/data", "source");
        for invalid in ["missing", "ordinary", "cycle"] {
            for source in [false, true] {
                for incoming in [false, true] {
                    let mut root = test_rule("//app:root", None);
                    let visibility = Visibility::from_labels(vec![
                        test_label("//app:__pkg__"),
                        test_label(&format!("//app:{invalid}")),
                    ])
                    .unwrap();
                    root.visibility = visibility.clone();
                    let mut consumer = test_rule("//app:consumer", None);
                    consumer
                        .srcs
                        .push(if source { ":data" } else { ":root" }.into());
                    let mut engine = test_engine(
                        f.0.clone(),
                        vec![
                            root,
                            consumer,
                            test_rule("//app:ordinary", None),
                            group("//app:cycle", &[], &["//app:cycle"]),
                        ],
                    );
                    Arc::make_mut(
                        engine
                            .packages
                            .get_mut(&test_label("//app:root").package_id())
                            .unwrap(),
                    )
                    .exports
                    .insert(test_label("//app:data"), visibility);
                    let target = if incoming {
                        "//app:consumer"
                    } else if source {
                        "//app:data"
                    } else {
                        "//app:root"
                    };
                    assert!(engine.select(&[target.into()], "").is_ok());
                    let error = engine
                        .build(&[test_label(target)], &f.0.join("cache"))
                        .unwrap_err();
                    assert!(
                        error.contains(match invalid {
                            "missing" => "not declared",
                            "ordinary" => "does not refer to a package group",
                            _ => "cycle",
                        }),
                        "{target}: {error}"
                    );
                    assert!(!f.0.join("cache").exists());
                }
            }
        }
    }

    #[test]
    fn package_group_visibility_uses_effective_macro_and_source_authorities() {
        let f = Fixture::new();
        f.write("app/data", "source");
        for requested in ["//producer:demo", "//producer:demo.out", "//app:data"] {
            for allowed in ["//defs", "//app", "@@dep//defs"] {
                let mut producer = test_rule("//producer:demo", Some(("//owner:m.bzl", "demo")));
                producer.visibility =
                    Visibility::from_labels(vec![test_label("//g:allow")]).unwrap();
                producer.outs.push("demo.out".into());
                let mut consumer = test_rule("//app:demo", Some(("//defs:m.bzl", "demo")));
                consumer.srcs.push(requested.into());
                let mut engine = test_engine(
                    f.0.clone(),
                    vec![producer, consumer, group("//g:allow", &[allowed], &[])],
                );
                Arc::make_mut(
                    engine
                        .packages
                        .get_mut(&test_label("//app:demo").package_id())
                        .unwrap(),
                )
                .exports
                .insert(
                    test_label("//app:data"),
                    Visibility::from_labels(vec![test_label("//g:allow")]).unwrap(),
                );
                let result = analyze_roots(&mut engine, &["//app:demo"]);
                assert_eq!(
                    result.is_ok(),
                    allowed == "//defs",
                    "{requested} {allowed}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn package_group_kind_checks_precede_callbacks_and_native_inputs_reject_groups() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "");
        f.write(
            "app/defs.bzl",
            "def impl(ctx):\n    fail('WRONG_KIND_CALLBACK_RAN')\nr = rule(implementation=impl)\n",
        );
        for build in [
            "package_group(name='root', includes=[':wrong'])",
            "filegroup(name='root', visibility=[':wrong'])",
        ] {
            f.write(
                "app/BUILD",
                &format!("load(':defs.bzl', 'r')\nr(name='wrong')\n{build}"),
            );
            let mut engine = Engine::new(f.0.clone());
            let error = engine
                .build(&[test_label("//app:root")], &f.0.join("cache"))
                .unwrap_err();
            assert!(
                error.contains("does not refer to a package group"),
                "{error}"
            );
            assert!(!error.contains("WRONG_KIND_CALLBACK_RAN"), "{error}");
        }
        for declaration in [
            "filegroup(name='root', srcs=[':g'])",
            "genrule(name='root', srcs=[':g'], outs=['out'], cmd='touch $@')",
        ] {
            f.write(
                "app/BUILD",
                &format!("package_group(name='g')\n{declaration}"),
            );
            let mut engine = Engine::new(f.0.clone());
            assert!(
                engine
                    .build(&[test_label("//app:root")], &f.0.join("cache"))
                    .unwrap_err()
                    .contains("misplaced")
            );
        }
        assert!(!f.0.join("cache").exists());
    }

    #[test]
    fn package_group_macro_namespace_is_checked_on_includes_and_cache_hits() {
        let mut owned = group("//app:outside", &["public"], &[]);
        owned.macro_owner = Some(MacroOwner {
            definition_package: test_label("//defs:m.bzl").package_id(),
            name: "demo".into(),
            attribute_labels: Arc::default(),
            parent: None,
            finalizer: false,
        });
        let mut engine = test_engine(
            PathBuf::new(),
            vec![owned, group("//app:root", &[], &["//app:outside"])],
        );
        assert!(engine.select(&["//app:outside".into()], "").is_ok());
        assert!(
            engine
                .resolve_group(&test_label("//app:root"), &mut Vec::new())
                .unwrap_err()
                .contains("violates macro naming rules")
        );
        assert!(engine.group_nodes.is_empty());
        let mut engine = test_engine(
            PathBuf::new(),
            vec![group("//app:outside", &["public"], &[])],
        );
        engine
            .resolve_group(&test_label("//app:outside"), &mut Vec::new())
            .unwrap();
        Arc::make_mut(
            engine
                .package_mut(&test_label("//app:outside").package_id())
                .rules
                .get_mut(&test_label("//app:outside"))
                .unwrap(),
        )
        .macro_owner = Some(MacroOwner {
            definition_package: test_label("//defs:m.bzl").package_id(),
            name: "demo".into(),
            attribute_labels: Arc::default(),
            parent: None,
            finalizer: false,
        });
        assert!(
            engine
                .resolve_group(&test_label("//app:outside"), &mut Vec::new())
                .unwrap_err()
                .contains("violates macro naming rules")
        );
    }

    #[test]
    fn package_group_provider_materializes_independent_frozen_instances_and_empty_files() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "");
        f.write("app/defs.bzl", r#"
def impl(ctx):
    a = ctx.attr.a[PackageSpecificationInfo]
    b = ctx.attr.b[PackageSpecificationInfo]
    a == b or fail("native equality")
    (a.contains("//allowed:x") and not b.contains("//allowed:x")) or fail("merged data")
    (b.contains("//different:x") and not a.contains("//different:x")) or fail("merged data")
    ctx.attr.a.files.to_list() == [] or fail("group artifacts")
    ctx.attr.a[DefaultInfo].files.to_list() == [] or fail("default artifacts")
    out = ctx.actions.declare_file("result")
    ctx.actions.write(out, str(a.contains("//allowed:x")) + ":" + str(b.contains("//allowed:x")))
    return [DefaultInfo(files=depset([out]))]
check = rule(implementation=impl, attrs={"a":attr.label(providers=[PackageSpecificationInfo]), "b":attr.label(providers=[PackageSpecificationInfo])})
def emit(name, visibility):
    native.package_group(name=name, packages=["//allowed"])
m = macro(implementation=emit)
"#);
        f.write("app/BUILD", "load(':defs.bzl', 'check', 'm')\nm(name='a')\npackage_group(name='b', packages=['//different'])\ncheck(name='consumer', a=':a', b=':b')\npackage(default_visibility=[':missing'])");
        // The consumer's bad default is intentional: no callback/action may run
        // until its outgoing visibility references have been validated.
        let mut engine = Engine::new(f.0.clone());
        let standalone = engine
            .build(&[test_label("//app:a")], &f.0.join("empty-cache"))
            .unwrap();
        assert!(standalone.outputs.is_empty());
        assert_eq!((standalone.executed, standalone.cache_hits), (0, 0));
        assert!(
            engine
                .build(&[test_label("//app:consumer")], &f.0.join("bad-cache"))
                .unwrap_err()
                .contains("not declared")
        );
        assert!(!f.0.join("bad-cache").exists());
        f.write("app/BUILD", "load(':defs.bzl', 'check', 'm')\nm(name='a')\npackage_group(name='b', packages=['//different'])\ncheck(name='consumer', a=':a', b=':b')");
        let mut engine = Engine::new(f.0.clone());
        for warm in [false, true] {
            let result = engine
                .build(&[test_label("//app:consumer")], &f.0.join("cache"))
                .unwrap();
            assert_eq!(std::fs::read(&result.outputs[0].1).unwrap(), b"True:False");
            assert_eq!(
                (result.executed, result.cache_hits),
                if warm { (0, 1) } else { (1, 0) }
            );
        }
        assert_eq!(engine.group_nodes.len(), 2);
    }

    #[test]
    fn package_group_source_default_visibility_and_public_normalization() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "");
        f.write("app/data", "source");
        f.write("app/BUILD", "filegroup(name='declares_source', srcs=['data'])\npackage(default_visibility=[':missing'])");
        let mut engine = Engine::new(f.0.clone());
        assert!(engine.select(&["//app:data".into()], "").is_ok());
        assert!(
            engine
                .build(&[test_label("//app:data")], &f.0.join("bad-cache"))
                .unwrap_err()
                .contains("not declared")
        );
        assert!(!f.0.join("bad-cache").exists());
        f.write("app/defs.bzl", "def impl(name, visibility):\n    native.filegroup(name=name, visibility=visibility)\nm=macro(implementation=impl)");
        f.write("app/BUILD", "load(':defs.bzl','m')\nm(name='root', visibility=['//nonexistent:group', '//visibility:public'])");
        let mut engine = Engine::new(f.0.clone());
        assert!(
            engine
                .build(&[test_label("//app:root")], &f.0.join("cache"))
                .unwrap()
                .outputs
                .is_empty()
        );
        assert!(engine.group_nodes.is_empty());
    }

    #[test]
    fn macro_authority_checks_both_directions_even_within_one_physical_package() {
        for macro_producer in [true, false] {
            let owner = ("//defs:macro.bzl", "demo");
            let producer = test_rule("//app:demo_secret", macro_producer.then_some(owner));
            let mut consumer = test_rule("//app:demo_use", (!macro_producer).then_some(owner));
            consumer.srcs.push("//app:demo_secret".into());
            let mut engine = test_engine(PathBuf::new(), vec![producer, consumer]);
            // A direct root is not itself subject to visibility. It also must
            // not let a subsequent unauthorized edge bypass the check via done.
            let error =
                analyze_roots(&mut engine, &["//app:demo_secret", "//app:demo_use"]).unwrap_err();
            assert_not_visible(&error, "//app:demo_secret", "//app:demo_use", false);
        }
    }

    #[test]
    fn shared_macro_definition_authority_allows_private_cross_package_edges() {
        let owner = Some(("//defs:macro.bzl", "demo"));
        let producer = test_rule("//one:demo_secret", owner);
        let mut consumer = test_rule("//two:demo_use", owner);
        consumer.srcs.push("//one:demo_secret".into());
        let mut engine = test_engine(PathBuf::new(), vec![producer, consumer]);
        let plan = analyze_roots(&mut engine, &["//two:demo_use"]).unwrap();
        assert_eq!(plan[0].label, test_label("//one:demo_secret"));
        assert_eq!(plan[1].label, test_label("//two:demo_use"));
    }

    #[test]
    fn authority_keeps_canonical_repositories_distinct_and_honors_explicit_grants() {
        let producer = test_rule("//app:demo_secret", Some(("@@dep//defs:m.bzl", "demo")));
        let mut consumer = test_rule("//app:demo_use", Some(("//defs:m.bzl", "demo")));
        consumer.srcs.push("//app:demo_secret".into());
        let mut engine = test_engine(PathBuf::new(), vec![producer.clone(), consumer.clone()]);
        assert!(
            analyze_roots(&mut engine, &["//app:demo_use"])
                .unwrap_err()
                .contains("not visible")
        );
        let mut producer = producer;
        producer.visibility =
            Visibility::Private.with_package(&test_label("//defs:x").package_id());
        let mut engine = test_engine(PathBuf::new(), vec![producer, consumer]);
        assert_eq!(
            analyze_roots(&mut engine, &["//app:demo_use"])
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn generated_output_visibility_uses_generator_authority() {
        for macro_producer in [true, false] {
            let owner = ("//defs:m.bzl", "demo");
            let mut producer = test_rule("//app:demo_make", macro_producer.then_some(owner));
            producer.outs.push("demo.out".into());
            let mut consumer = test_rule("//app:demo_use", (!macro_producer).then_some(owner));
            consumer.srcs.push("//app:demo.out".into());
            let mut engine = test_engine(PathBuf::new(), vec![producer, consumer]);
            assert_not_visible(
                &analyze_roots(&mut engine, &["//app:demo_make", "//app:demo_use"]).unwrap_err(),
                "//app:demo.out",
                "//app:demo_use",
                false,
            );
        }
    }

    #[test]
    fn macro_namespace_requires_separator_and_nonempty_suffix_for_every_rule_kind() {
        for kind in [RuleKind::Filegroup, RuleKind::Genrule, RuleKind::Custom] {
            for (name, valid) in [
                ("demo", true),
                ("demo_x", true),
                ("demo-x", true),
                ("demo.x", true),
                ("demo_", false),
                ("demo-", false),
                ("demo.", false),
                ("demox", false),
                ("demo/x", false),
                ("other", false),
            ] {
                let mut rule = test_rule(&format!("//app:{name}"), Some(("//defs:m.bzl", "demo")));
                rule.kind = kind.clone();
                let mut engine = test_engine(PathBuf::new(), vec![rule]);
                let result = analyze_roots(&mut engine, &[&format!("//app:{name}")]);
                assert_eq!(result.is_ok(), valid, "{kind:?}: {name}");
                if let Err(error) = result {
                    assert!(error.contains("violates macro naming rules"), "{error}");
                }
            }
        }
    }

    #[test]
    fn outside_namespace_output_is_queryable_and_emitted_but_not_a_build_target() {
        let f = Fixture::new();
        let mut rule = test_rule("//app:demo", Some(("//defs:m.bzl", "demo")));
        rule.kind = RuleKind::Genrule;
        rule.outs.push("outside.out".into());
        rule.cmd = Some("printf macro-output > $@".into());
        let mut engine = test_engine(f.0.clone(), vec![rule.clone()]);
        assert_eq!(
            engine.select(&["//app:all".into()], "").unwrap(),
            vec![rule.label.clone()]
        );
        assert_eq!(
            engine.select(&["//app:outside.out".into()], "").unwrap(),
            vec![test_label("//app:outside.out")]
        );
        let built = engine
            .build(&[rule.label.clone()], &f.0.join("cache"))
            .unwrap();
        assert_eq!(built.executed, 1);
        assert_eq!(std::fs::read(&built.outputs[0].1).unwrap(), b"macro-output");
        for roots in [
            vec!["//app:outside.out"],
            vec!["//app:demo", "//app:outside.out"],
            vec!["//app:outside.out", "//app:demo"],
        ] {
            let mut engine = test_engine(f.0.clone(), vec![rule.clone()]);
            let roots = roots.into_iter().map(test_label).collect::<Vec<_>>();
            let error = engine
                .build(&roots, &f.0.join("rejected-cache"))
                .unwrap_err();
            assert!(error.contains("//app:outside.out"), "{error}");
            assert!(error.contains("violates macro naming rules"), "{error}");
            assert!(!f.0.join("rejected-cache").exists());
        }
    }

    #[test]
    fn valid_output_cannot_hide_invalid_generator_and_unselected_rule_does_not_poison_build() {
        let mut invalid = test_rule("//app:outside", Some(("//defs:m.bzl", "demo")));
        invalid.outs.push("demo.out".into());
        let valid = test_rule("//app:demo_ok", Some(("//defs:m.bzl", "demo")));
        let mut engine = test_engine(PathBuf::new(), vec![invalid, valid]);
        assert_eq!(engine.select(&["//app:all".into()], "").unwrap().len(), 2);
        assert!(
            engine
                .select(&["//app:outside".into(), "//app:demo.out".into()], "")
                .is_ok()
        );
        assert_eq!(
            analyze_roots(&mut engine, &["//app:demo_ok"])
                .unwrap()
                .len(),
            1
        );
        let error = analyze_roots(&mut engine, &["//app:demo.out"]).unwrap_err();
        assert!(error.contains("//app:outside"), "{error}");
        assert!(error.contains("violates macro naming rules"), "{error}");
    }

    #[test]
    fn macro_only_source_reference_does_not_create_source_even_with_same_authority() {
        let f = Fixture::new();
        f.write("app/data", "source");
        let mut rule = test_rule("//app:demo", Some(("//app:m.bzl", "demo")));
        rule.srcs.push(":data".into());
        let mut engine = test_engine(f.0.clone(), vec![rule]);
        assert!(
            engine
                .select(&["//app:data".into()], "")
                .unwrap_err()
                .contains("not declared")
        );
        assert!(
            analyze_roots(&mut engine, &["//app:demo"])
                .unwrap_err()
                .contains("not declared")
        );
    }

    fn source_path(engine: &mut Engine, label: &str) -> Result<PathBuf, String> {
        match engine.target(&test_label(label))? {
            Target::Source(path) => Ok(path),
            Target::Rule(rule) | Target::Output(rule, _) => Err(format!("rule {}", rule.label)),
        }
    }

    /// A directory's probe is its repository's (the boundary depends on
    /// the repository's ignore list): the same path probed for another
    /// repository is not an answer.
    #[test]
    fn source_directory_probes_are_per_repository() {
        let mut probes = SourceProbeMap::default();
        let path = PathBuf::from("/ws/nested/sub");
        SourceProbes::put(
            &mut probes,
            "nested+",
            path.clone(),
            SourceDirProbe {
                found: DirProbe::Dir {
                    symlink: false,
                    boundary: true,
                },
                recorded: None,
            },
        );
        assert!(SourceProbes::get(&probes, "", &path).is_none());
        assert!(matches!(
            SourceProbes::get(&probes, "nested+", &path).map(|probe| probe.found),
            Some(DirProbe::Dir { boundary: true, .. })
        ));
    }

    #[test]
    fn source_targets_use_the_package_input_index_and_are_memoized_unless_linked() {
        let f = Fixture::new();
        f.write("app/data", "source");
        f.write("app/dir/nested", "x");
        f.write("app/macro_only", "x");
        std::os::unix::fs::symlink("data", f.0.join("app/link")).unwrap();
        let mut ordinary = test_rule("//app:files", None);
        ordinary.srcs.extend(
            [":data", ":missing", ":dir", ":link", "//app:canonical"]
                .map(crate::interner::IStr::new),
        );
        ordinary.package_metadata = vec!["//app:metadata".into()];
        let mut macro_rule = test_rule("//app:demo", Some(("//app:m.bzl", "demo")));
        macro_rule.srcs.push(":macro_only".into());
        let mut engine = test_engine(f.0.clone(), vec![ordinary, macro_rule]);
        // Repeated lookups answer exactly like the first (the linear scan's
        // predicate, precomputed once for the package).
        for _ in 0..2 {
            assert_eq!(
                source_path(&mut engine, "//app:data").unwrap(),
                f.0.join("app/data")
            );
            assert_eq!(
                source_path(&mut engine, "//app:missing").unwrap(),
                f.0.join("app/missing")
            );
            assert_eq!(
                source_path(&mut engine, "//app:dir").unwrap(),
                f.0.join("app/dir")
            );
            assert_eq!(
                source_path(&mut engine, "//app:link").unwrap(),
                f.0.join("app/data")
            );
            assert_eq!(
                source_path(&mut engine, "//app:canonical").unwrap(),
                f.0.join("app/canonical")
            );
            assert_eq!(
                source_path(&mut engine, "//app:metadata").unwrap(),
                f.0.join("app/metadata")
            );
            assert_eq!(
                source_path(&mut engine, "//app:files").unwrap_err(),
                "rule //app:files"
            );
            for undeclared in ["//app:macro_only", "//app:undeclared"] {
                let error = source_path(&mut engine, undeclared).unwrap_err();
                assert!(error.contains("not declared in package 'app'"), "{error}");
            }
        }
        assert_eq!(engine.declared_inputs.len(), 1);
        assert_eq!(
            engine.missing_sources,
            ["canonical", "metadata", "missing"]
                .map(|name| (
                    f.0.join("app").join(name),
                    test_label(&format!("//app:{name}"))
                ))
                .into_iter()
                .collect::<BTreeMap<_, _>>()
        );
        assert_eq!(engine.source_directories.len(), 1);
        for memoized in ["//app:data", "//app:missing", "//app:dir", "//app:metadata"] {
            assert!(engine.source_targets.contains_key(&test_label(memoized)));
        }
        // A symlinked source resolves under the link policy of the
        // repositories materialized so far: it is resolved on every lookup.
        assert!(
            !engine
                .source_targets
                .contains_key(&test_label("//app:link"))
        );
        assert!(
            !engine
                .source_targets
                .contains_key(&test_label("//app:undeclared"))
        );
    }

    #[test]
    fn source_paths_keep_first_occurrences_in_order_without_generated_inputs() {
        let artifact = |real: &str, producer: Option<usize>| {
            Artifact::new(
                real.into(),
                real.into(),
                producer.map(|index| ("//app:gen".to_owned(), index)),
                "//app:x",
                false,
                false,
            )
        };
        let inputs = [
            artifact("b", None),
            artifact("a", None),
            artifact("gen", Some(0)),
            artifact("b", None),
            artifact("c", None),
            artifact("a", None),
        ];
        assert_eq!(
            source_paths(&inputs),
            ["b", "a", "c"].map(PathBuf::from).to_vec()
        );
    }

    /// MEM2: a planned action's source paths are derived from its planned
    /// inputs exactly when that reproduces [`source_paths`] of the inputs it
    /// was planned from; otherwise (an unplanted source) the list is kept.
    #[test]
    fn source_inputs_are_derived_from_the_planned_action_only_when_equal() {
        let artifact = |real: &str, exec: &str, producer: Option<usize>| {
            Artifact::new(
                real.into(),
                exec.into(),
                producer.map(|index| ("//app:gen".to_owned(), index)),
                "//app:x",
                false,
                false,
            )
        };
        let plan = |inputs: Vec<Artifact>, ignored: &IgnoredSubdirectories| {
            let sources = source_paths(&inputs);
            let action = Action {
                id: "//app:x#0".into(),
                outputs: vec!["bazel-out/bin/app/out".into()],
                ..Action::default()
            };
            let planned =
                plan_action(action, inputs, ignored, &std::sync::OnceLock::new()).unwrap();
            (
                SourceInputs::planned(sources.clone(), &planned, Vec::new()),
                planned,
                sources,
            )
        };
        // Planted sources, one staged twice (same real path at another
        // execution path), and a generated input: derived.
        let (derived, planned, sources) = plan(
            vec![
                artifact("/ws/app/b", "app/b", None),
                artifact("/ws/app/a", "app/a", None),
                artifact("bazel-out/bin/app/gen", "bazel-out/bin/app/gen", Some(0)),
                artifact("/ws/app/b", "app/tree/b", None),
            ],
            &IgnoredSubdirectories::default(),
        );
        assert!(derived.own.is_none());
        assert_eq!(
            derived.own_where(&planned, &|_| true),
            sources.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            sources,
            ["/ws/app/b", "/ws/app/a"].map(PathBuf::from).to_vec()
        );
        // Filtered before the deduplication: the same paths, in order.
        assert_eq!(
            derived.own_where(&planned, &|path| path != Path::new("/ws/app/b")),
            [Path::new("/ws/app/a")]
        );
        assert_eq!(
            derived.listed_where(&planned, &|path| path != Path::new("/ws/app/a")),
            [Path::new("/ws/app/b")]
        );
        // A main-repository source below an ignored directory is not
        // planted (not in the action's inputs) but still checked: kept.
        let ignored = IgnoredSubdirectories::new(vec!["ignored".into()], Vec::new());
        let (kept, planned, sources) = plan(
            vec![
                artifact("/ws/app/a", "app/a", None),
                artifact("/ws/ignored/c", "ignored/c", None),
            ],
            &ignored,
        );
        assert_eq!(planned.action.inputs.len(), 1);
        assert_eq!(kept.own.as_ref(), Some(&sources));
        assert_eq!(
            kept.own_where(&planned, &|_| true),
            sources.iter().collect::<Vec<_>>()
        );
    }

    /// The occurrences of inputs beginning with shared ones (SharedInputs)
    /// are the full pass's whenever they are reused; otherwise the full
    /// pass runs (and reports the error).
    #[test]
    fn generated_inputs_are_one_input_by_producer_class_not_id() {
        let generated = |id: &str, index: usize, owner: &str| {
            Artifact::new(
                "bazel-out/k8-fastbuild/bin/p/out".into(),
                "bazel-out/k8-fastbuild/bin/p/out".into(),
                Some((id.into(), index)),
                owner,
                false,
                false,
            )
        };
        // A shared action's output as two registrants name it (their own
        // action ids): one input.
        let winner = generated("//p:a#0", 1, "//p:a");
        let loser = generated("//p:b#3", 1, "//p:b");
        assert_eq!(
            input_occurrences(&[winner.clone(), loser.clone()]),
            Ok(vec![Occurrence::Kept, Occurrence::SameReal])
        );
        // Another output index at the exec path, or a source there: other
        // artifacts.
        assert!(input_occurrences(&[winner.clone(), generated("//p:b#3", 2, "//p:b")]).is_err());
        let source = Artifact::new(
            "bazel-out/k8-fastbuild/bin/p/out".into(),
            "bazel-out/k8-fastbuild/bin/p/out".into(),
            None,
            "//p:out",
            false,
            false,
        );
        assert!(input_occurrences(&[winner, source]).is_err());
        assert_eq!(loser.producer_class(), Some(1));
    }

    #[test]
    fn shared_input_occurrences_are_the_full_ones() {
        let artifact = |real: &str, exec: &str, owner: &str| {
            Artifact::new(real.into(), exec.into(), None, owner, false, false)
        };
        let py = |name: &str| {
            artifact(
                &format!("/cache/py/{name}"),
                &format!("external/py/{name}"),
                "@@py//:files",
            )
        };
        let run = vec![
            py("bin/python3"),
            py("lib/os.py"),
            py("lib/os.py"),
            py("lib/re.py"),
        ];
        let files: Vec<File> = run.iter().map(|artifact| artifact.file.clone()).collect();
        let index = ArtifactIndex::default();
        for artifact in &run {
            register_artifact(&index, &artifact.file, artifact);
        }
        let memo = delta::InputMemos::default();
        let flat = crate::starlark_types::FlatFiles::of_files(files);
        let shared = SharedInputs::resolve(&memo, &index, &flat).unwrap();
        let own = artifact("/ws/p/x.py", "p/x.py", "//p:x");
        let cases: Vec<(Vec<Artifact>, usize)> = vec![
            // The interpreter before its runtime, the source after.
            (
                [vec![py("bin/python3")], run.clone(), vec![own.clone()]].concat(),
                1,
            ),
            // A later own input at a shared path.
            (
                [run.clone(), vec![py("lib/re.py"), own.clone()]].concat(),
                0,
            ),
            // An earlier own input at a shared path with another real path.
            (
                [
                    vec![artifact(
                        "/elsewhere/os.py",
                        "external/py/lib/os.py",
                        "@@py//:files",
                    )],
                    run.clone(),
                ]
                .concat(),
                1,
            ),
            // Another artifact at a shared path.
            (
                [
                    run.clone(),
                    vec![artifact("/x", "external/py/lib/re.py", "//other:x")],
                ]
                .concat(),
                0,
            ),
        ];
        let mut reused = 0;
        for (inputs, start) in &cases {
            let full = input_occurrences(inputs);
            if let Some(occurrences) = shared.occurrences(inputs, *start) {
                reused += 1;
                assert_eq!(Ok(occurrences), full);
            }
        }
        assert_eq!(reused, 2);
        assert!(input_occurrences(&cases[3].0).is_err());
        // One resolution per walk.
        assert!(Arc::ptr_eq(
            &shared,
            &SharedInputs::resolve(&memo, &index, &flat).unwrap()
        ));
    }

    /// A later occurrence of a source's execution path at the kept one's
    /// real path (a spawn's interpreter, also one of its runtime inputs)
    /// changes no source path: the sources are derived without listing
    /// them; at another real path they are compared as before.
    #[test]
    fn same_real_duplicates_need_no_source_path_comparison() {
        let artifact = |real: &str, exec: &str| {
            Artifact::new(real.into(), exec.into(), None, "@@py//:files", false, false)
        };
        let plan = |inputs: Vec<Artifact>| {
            let action = Action {
                id: "//app:x#0".into(),
                outputs: vec!["bazel-out/bin/app/out".into()],
                ..Action::default()
            };
            let (planned, dropped) = plan_listed_action(
                action,
                &inputs,
                &IgnoredSubdirectories::default(),
                &std::sync::OnceLock::new(),
                false,
                None,
            )
            .unwrap();
            let derived = SourceInputs::planned(source_paths(&inputs), &planned, Vec::new());
            (dropped, derived.own.is_none(), planned.action.inputs.len())
        };
        let python = "/cache/py/bin/python3";
        let same = vec![
            artifact(python, "external/py/bin/python3"),
            artifact("/cache/py/lib/os.py", "external/py/lib/os.py"),
            artifact(python, "external/py/bin/python3"),
        ];
        assert_eq!(plan(same), (false, true, 2));
        let other = vec![
            artifact(python, "external/py/bin/python3"),
            artifact("/elsewhere/python3", "external/py/bin/python3"),
        ];
        let (dropped, derived, listed) = plan(other);
        assert!(dropped);
        assert!(!derived);
        assert_eq!(listed, 1);
    }

    #[test]
    fn source_analysis_runs_once_per_label_and_failures_are_not_memoized() {
        let f = Fixture::new();
        f.write("app/data", "source");
        f.write("app/grouped", "source");
        let mut consumer = test_rule("//app:files", None);
        consumer
            .srcs
            .extend([":data", ":data", ":grouped"].map(crate::interner::IStr::new));
        let mut engine = test_engine(f.0.clone(), vec![consumer]);
        // The source's own visibility names a package group that does not exist.
        engine
            .package_mut(&test_label("//app:grouped").package_id())
            .exports
            .insert(
                test_label("//app:grouped"),
                Visibility::Labels(vec![test_label("//app:no_group")]),
            );
        let top = engine.configurations.top();
        let analyze = |engine: &mut Engine, label: &str| {
            engine.analyze(
                &test_label(label),
                top,
                &mut Vec::new(),
                &mut ConfiguredNodes::default(),
                &mut Plan::new(),
            )
        };
        analyze(&mut engine, "//app:data").unwrap();
        assert!(engine.analyzed_sources.contains(&test_label("//app:data")));
        analyze(&mut engine, "//app:data").unwrap();
        let first = analyze(&mut engine, "//app:grouped").unwrap_err();
        assert!(first.contains("no_group"), "{first}");
        assert_eq!(analyze(&mut engine, "//app:grouped").unwrap_err(), first);
        assert_eq!(engine.analyzed_sources.len(), 1);
    }

    #[test]
    fn explicit_export_or_unbuilt_ordinary_reference_establishes_macro_source() {
        let f = Fixture::new();
        f.write("app/data", "source");
        for exported in [true, false] {
            let mut macro_rule = test_rule("//app:demo", Some(("//app:m.bzl", "demo")));
            macro_rule.srcs.push(":data".into());
            let mut engine = test_engine(f.0.clone(), vec![macro_rule]);
            let source = test_label("//app:data");
            let package = engine.package_mut(&source.package_id());
            if exported {
                package.exports.insert(source.clone(), Visibility::Private);
            } else {
                let mut ordinary = test_rule("//app:unselected", None);
                ordinary.srcs.push(":data".into());
                package
                    .rules
                    .insert(ordinary.label.clone(), Arc::new(ordinary));
            }
            assert_eq!(
                engine.select(&["//app:data".into()], "").unwrap(),
                vec![source]
            );
            let plan = analyze_roots(&mut engine, &["//app:demo"]).unwrap();
            assert_eq!(plan.len(), 1);
            assert_eq!(plan[0].label, test_label("//app:demo"));
        }
    }

    #[test]
    fn reserved_macro_name_cannot_be_an_implicit_source_but_rules_and_outputs_win() {
        let f = Fixture::new();
        f.write("app/demo", "source");
        let mut ordinary = test_rule("//app:ordinary", None);
        ordinary.srcs.push(":demo".into());
        let mut engine = test_engine(f.0.clone(), vec![ordinary]);
        let label = test_label("//app:demo");
        Arc::make_mut(engine.packages.get_mut(&label.package_id()).unwrap())
            .macro_names
            .insert("demo".into());
        assert!(
            engine
                .select(&["//app:demo".into()], "")
                .unwrap_err()
                .contains("not declared")
        );
        let rule = test_rule("//app:demo", Some(("//defs:m.bzl", "demo")));
        engine
            .package_mut(&label.package_id())
            .rules
            .insert(label.clone(), Arc::new(rule));
        assert!(matches!(engine.target(&label), Ok(Target::Rule(_))));
        let output = test_label("//app:reserved_output");
        Arc::make_mut(engine.packages.get_mut(&label.package_id()).unwrap())
            .macro_names
            .insert(output.name.to_string());
        engine
            .generated
            .insert(output.clone(), (label, output.name.to_string()));
        assert!(matches!(engine.target(&output), Ok(Target::Output(_, _))));
    }

    #[test]
    fn macro_source_visibility_uses_physical_source_and_definition_consumer_authorities() {
        let f = Fixture::new();
        f.write("app/data", "source");
        for exported in [true, false] {
            let mut consumer = test_rule("//app:demo", Some(("//defs:m.bzl", "demo")));
            consumer.srcs.push(":data".into());
            let mut ordinary = test_rule("//app:ordinary", None);
            ordinary.srcs.push(":data".into());
            let mut engine = test_engine(f.0.clone(), vec![consumer, ordinary]);
            let source = test_label("//app:data");
            if exported {
                Arc::make_mut(engine.packages.get_mut(&source.package_id()).unwrap())
                    .exports
                    .insert(source.clone(), Visibility::Private);
            }
            assert_not_visible(
                &analyze_roots(&mut engine, &["//app:demo"]).unwrap_err(),
                "//app:data",
                "//app:demo",
                true,
            );
            let package = engine.package_mut(&source.package_id());
            let grant = Visibility::Private.with_package(&test_label("//defs:x").package_id());
            if exported {
                package.exports.insert(source, grant);
            } else {
                package.default_visibility = grant;
            }
            assert_eq!(
                analyze_roots(&mut engine, &["//app:demo"]).unwrap().len(),
                1
            );
        }
    }

    #[allow(unsafe_code)] // the test sets the process env (edition 2024)
    /// N63 follow-up 2: two `build()` calls on ONE Engine recompute the
    /// workspace status per build (the OnceLock is per build, reset in
    /// plan_build): a changed SOURCE_DATE_EPOCH between the builds lands
    /// in the second build's volatile-status.txt. Reading the env var is
    /// process-global, so this test owns it exclusively (no other test in
    /// this binary sets SOURCE_DATE_EPOCH; the status unit tests use the
    /// pure function with an explicit client env).
    #[test]
    fn workspace_status_recomputes_on_each_build_of_one_engine() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "");
        f.write(
            "BUILD",
            "genrule(name='g',outs=['g.txt'],cmd='printf x > $@')\n",
        );
        let cache = f.0.join("cache");
        // Inject each build's client environment deterministically into
        // the (fresh, per-build) ActionPlanning status cell — the real
        // process env is read once per Engine by the general cell and
        // cannot be varied per build in-process reliably.
        let _guard = env_lock().lock().unwrap();
        let volatile_bytes = |cache: &std::path::Path| -> Vec<u8> {
            // The volatile content of THIS build: materialized (hardlinked
            // from its cache entry at execution). Several cache entries
            // may hold volatile-status.txt; the one whose bytes parse
            // with the newest BUILD_TIMESTAMP is the latest write.
            let actions = cache.join("actions");
            let mut best: Option<(i64, Vec<u8>)> = None;
            for entry in std::fs::read_dir(&actions).unwrap().flatten() {
                let path = entry.path().join("outputs/bazel-out/volatile-status.txt");
                if path.exists() {
                    let bytes = std::fs::read(&path).unwrap();
                    let text = String::from_utf8_lossy(&bytes);
                    let stamp: i64 = text
                        .lines()
                        .find_map(|l| l.strip_prefix("BUILD_TIMESTAMP "))
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    if best.as_ref().is_none_or(|(s, _)| stamp >= *s) {
                        best = Some((stamp, bytes));
                    }
                }
            }
            best.expect("volatile status output materialized").1
        };
        let mut engine = Engine::new(f.0.clone());
        // ActionPlanning (and both its env cells) is created fresh by
        // every plan_build, so setting the process env before each build
        // deterministically varies the second build's status.
        unsafe { std::env::set_var("SOURCE_DATE_EPOCH", "1700000000") };
        let first = engine.build(&[test_label("//:g")], &cache).unwrap();
        assert_eq!(first.executed, 1);
        let one = volatile_bytes(&cache);
        unsafe { std::env::set_var("SOURCE_DATE_EPOCH", "1800000000") };
        let second = engine.build(&[test_label("//:g")], &cache).unwrap();
        assert_eq!(second.executed, 0, "the genrule itself stays cached");
        let two = volatile_bytes(&cache);
        unsafe { std::env::remove_var("SOURCE_DATE_EPOCH") };
        assert_ne!(one, two, "the second build recomputed the status");
        assert!(
            String::from_utf8_lossy(&one).contains("BUILD_TIMESTAMP 1700000000\n"),
            "{}",
            String::from_utf8_lossy(&one)
        );
        assert!(
            String::from_utf8_lossy(&two).contains("BUILD_TIMESTAMP 1800000000\n"),
            "{}",
            String::from_utf8_lossy(&two)
        );
    }

    /// Serializes the env-mutating workspace status test above against
    /// any other test thread that builds with the default client env.
    fn env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    #[test]
    fn macro_dynamic_artifact_filename_is_not_a_namespace_target() {
        let f = Fixture::new();
        f.write("MODULE.bazel", "");
        f.write(
            "app/BUILD",
            "load(':defs.bzl','write')\nwrite(name='demo')\n",
        );
        f.write("app/defs.bzl", "def _impl(ctx):\n    out = ctx.actions.declare_file('outside.txt')\n    ctx.actions.write(out, str(ctx.label))\n    return [DefaultInfo(files=depset([out]))]\nwrite = rule(implementation=_impl)\n");
        let label = test_label("//app:demo");
        let mut engine = Engine::new(f.0.clone());
        engine.load_package(&label.package_id()).unwrap();
        Arc::make_mut(
            engine
                .package_mut(&label.package_id())
                .rules
                .get_mut(&label)
                .unwrap(),
        )
        .macro_owner = Some(MacroOwner {
            definition_package: test_label("//defs:m.bzl").package_id(),
            name: "demo".into(),
            attribute_labels: Arc::default(),
            parent: None,
            finalizer: false,
        });
        let result = engine.build(&[label], &f.0.join("cache")).unwrap();
        assert_eq!(result.executed, 1);
        assert_eq!(
            std::fs::read(&result.outputs[0].1).unwrap(),
            b"@@//app:demo"
        );
        assert!(engine.select(&["//app:outside.txt".into()], "").is_err());
    }

    #[test]
    fn external_artifact_short_paths_are_metadata_only() {
        for (exec, producer, expected) in [
            ("external/dep+/p/in", None, "../dep+/p/in"),
            (
                "bazel-out/k8-fastbuild/bin/external/dep+/p/out",
                Some(("action".into(), 0)),
                "../dep+/p/out",
            ),
        ] {
            let artifact = Artifact::new(
                PathBuf::from("/real/local/root/p/in"),
                PathBuf::from(exec),
                producer,
                "@@dep+//p:target",
                false,
                false,
            );
            assert_eq!(artifact.file().short_path, expected);
            assert_eq!(artifact.file().path, exec);
        }
        let main = Artifact::new(
            PathBuf::from("/root/external/dep/in"),
            PathBuf::from("external/dep/in"),
            None,
            "//external/dep:in",
            false,
            false,
        );
        assert_eq!(main.file().short_path, "external/dep/in");
    }

    #[test]
    fn custom_canonical_main_sources_are_not_rebased_to_external() {
        let engine = Engine::new(PathBuf::new());
        let mut rule = Rule {
            label: Label::parse_canonical("@@dep+//p:target").unwrap(),
            kind: RuleKind::Custom,
            srcs: vec![],
            outs: vec![],
            cmd: None,
            visibility: Default::default(),
            custom: None,
            macro_owner: None,
            native: None,
            unanalyzed: Vec::new(),
            package_metadata: Vec::new(),
            location: None,
            explicit_visibility: false,
            call_stack: Arc::from([]),
            generator: None,
        };
        assert_eq!(
            engine.resolve_rule_src(&rule, "//p:in").unwrap().repository,
            ""
        );
        rule.kind = RuleKind::Filegroup;
        assert_eq!(
            engine.resolve_rule_src(&rule, "//p:in").unwrap().repository,
            "dep+"
        );
    }

    fn source_file(path: &Path) -> File {
        File::new(FileData {
            path: path.to_string_lossy().into_owned(),
            short_path: path.to_string_lossy().into_owned(),
            owner: String::new().into(),
            is_source: true,
            is_directory: false,
            is_symlink: false,
        })
    }

    #[test]
    fn external_make_locations_and_rule_directory_use_execution_paths() {
        let label = Label::parse_canonical("@@dep+//p:target").unwrap();
        let input = label.with_name("in").unwrap().source_exec_path();
        let output = label
            .with_name("nested/out")
            .unwrap()
            .generated_exec_path(crate::label::GENERATED_EXEC_ROOT);
        let mut locations = crate::location_expander::LocationMap::default();
        locations.add("@@dep+//p:in", [source_file(&input)]);
        let repositories = RepositorySet::new(PathBuf::new());
        let parse = |text: &str| repositories.parse(text, &label.repository, &label.package);
        let expanded = expand_genrule_command(
            "$(location //p:in) $(location :in) $(RULEDIR) $(@D)",
            &[],
            &[output],
            &PathBuf::from(crate::label::GENERATED_EXEC_ROOT).join(label.package_exec_path()),
            &crate::ctx_surface::CtxSurface::default(),
            &locations,
            &parse,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            expanded,
            "external/dep+/p/in external/dep+/p/in bazel-out/k8-fastbuild/bin/external/dep+/p bazel-out/k8-fastbuild/bin/external/dep+/p/nested"
        );
    }

    #[test]
    fn location_expansion_shell_escapes_each_path_but_srcs_do_not() {
        let label = Label::parse_canonical("//p:target").unwrap();
        let spaced = label.with_name("a b (1).pdf").unwrap().source_exec_path();
        let quoted = label.with_name("it's").unwrap().source_exec_path();
        let plain = label.with_name("plain.txt").unwrap().source_exec_path();
        let mut locations = crate::location_expander::LocationMap::default();
        locations.add("//p:a b.pdf", [source_file(&spaced)]);
        locations.add(
            "//p:group",
            [
                source_file(&spaced),
                source_file(&quoted),
                source_file(&plain),
            ],
        );
        let parse = |text: &str| Label::parse(text, "p");
        let expanded = expand_genrule_command(
            // The first ')' ends the reference (TemplateExpander.scanVariable).
            "$(location :a b.pdf)|$(locations :group)|$(SRCS)",
            &[spaced, plain],
            &[],
            Path::new("bazel-out/k8-fastbuild/bin/p"),
            &crate::ctx_surface::CtxSurface::default(),
            &locations,
            &parse,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            expanded,
            "'p/a b (1).pdf'|'p/a b (1).pdf' 'p/it'\\''s' p/plain.txt|p/a b (1).pdf p/plain.txt"
        );
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = crate::test_temp::root().join(format!(
                "engine-repositories-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        fn write(&self, path: &str, contents: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `Engine::source_target`'s symlinked-source memo never keeps a
    /// lookup whose link hops into another live repository's root (an
    /// order-dependent decision), whatever thread made it: outside the
    /// recording window, on the coordinator (no no-demand mode), nothing
    /// else marks it. So a fork's lookup on a no-demand thread (a scratch
    /// engine's speculation on the pool) notes it again and its node is
    /// handed back to the sequential pass, as without the memo. A link
    /// within its own repository is kept.
    #[test]
    fn a_symlinked_source_hopping_into_another_live_root_is_never_kept() {
        let f = Fixture::new();
        f.write("BUILD", "");
        // `data` is a local module (its root a workspace directory, not a
        // store tree, which would anchor the link in any order).
        f.write("data_dir/MODULE.bazel", "module(name = 'data')\n");
        f.write("data_dir/BUILD.bazel", "exports_files(['file.txt'])\n");
        f.write("data_dir/file.txt", "data");
        f.write(
            "rules.bzl",
            concat!(
                "def _linker(ctx):\n",
                "    ctx.file('BUILD.bazel', 'exports_files([\"hop.txt\", \"inner.txt\"])')\n",
                "    ctx.file('real.txt', 'real')\n",
                "    ctx.symlink(ctx.attr.target, 'hop.txt')\n",
                "    ctx.symlink('real.txt', 'inner.txt')\n",
                "linker = repository_rule(_linker, attrs = {'target': attr.label()})\n",
            ),
        );
        f.write(
            "MODULE.bazel",
            concat!(
                "bazel_dep(name = 'data')\n",
                "local_path_override(module_name = 'data', path = 'data_dir')\n",
                "linker = use_repo_rule('//:rules.bzl', 'linker')\n",
                "linker(name = 'linker', target = '@data//:file.txt')\n",
            ),
        );
        let mut engine = Engine::new(f.0.clone());
        let label = |name: &str| {
            engine
                .repositories
                .parse(&format!("@linker//:{name}"), "", "")
                .unwrap()
        };
        let (hop, inner) = (label("hop.txt"), label("inner.txt"));
        // The coordinator's lookups.
        let _ = crate::repository_demand::take_order_dependent();
        for source in [&hop, &inner] {
            assert!(
                matches!(engine.target(source), Ok(Target::Source(_))),
                "{source}"
            );
        }
        assert!(engine.linked_sources.contains_key(&inner), "kept");
        assert!(!engine.linked_sources.contains_key(&hop), "not kept");
        // A scratch engine's (a fork, on a no-demand thread).
        let mut fork = engine.fork_for_verify();
        let _no_demand = crate::repository_demand::no_demand();
        assert!(matches!(fork.target(&inner), Ok(Target::Source(_))));
        assert!(!crate::repository_demand::take_order_dependent());
        assert!(matches!(fork.target(&hop), Ok(Target::Source(_))));
        assert!(
            crate::repository_demand::take_order_dependent(),
            "the hop is noted again"
        );
    }

    /// A workspace whose `//:top` depends on `//:leaf` in the target and
    /// (cfg = "exec") the exec configuration, every rule resolving a
    /// toolchain, with the explicit host platform //p:linux.
    fn two_configuration_engine(
        build: &str,
        registrations: &str,
        extra_defs: &str,
    ) -> (Fixture, Engine) {
        let f = Fixture::new();
        f.write(
            "MODULE.bazel",
            &format!("module(name='main')\nregister_toolchains('//tc:all'{registrations})\n"),
        );
        f.write(
            "os/BUILD",
            "constraint_setting(name='os', visibility=['//visibility:public'])\nconstraint_value(name='linux', constraint_setting=':os', visibility=['//visibility:public'])\n",
        );
        f.write(
            "p/BUILD",
            "platform(name='linux', constraint_values=['//os:linux'], visibility=['//visibility:public'])\n",
        );
        f.write("r/BUILD", "");
        f.write(
            "r/defs.bzl",
            &format!("def _impl_impl(ctx):\n    return [platform_common.ToolchainInfo(name='tc'), DefaultInfo()]\nimpl = rule(implementation=_impl_impl)\ndef _gen_impl(ctx):\n    out = ctx.actions.declare_file(ctx.label.name + '.txt')\n    ctx.actions.write(out, ' '.join([f.path for f in ctx.files.tool + ctx.files.dep]) + ctx.toolchains['//tc:type'].name)\n    return [DefaultInfo(files=depset([out] + ctx.files.tool + ctx.files.dep))]\ngen = rule(implementation=_gen_impl, toolchains=['//tc:type'], attrs={{'tool': attr.label(cfg='exec'), 'dep': attr.label()}})\n{extra_defs}"),
        );
        f.write(
            "tc/BUILD",
            "load('//r:defs.bzl', 'impl')\ntoolchain_type(name='type', visibility=['//visibility:public'])\nimpl(name='impl')\ntoolchain(name='tc', toolchain_type=':type', toolchain=':impl')\n",
        );
        f.write("BUILD", build);
        let mut engine = Engine::new(f.0.clone());
        let mut options = crate::configuration::CommandLineOptions::default();
        options.parse("--host_platform=//p:linux", None).unwrap();
        engine.set_configuration(
            options
                .configuration(&crate::configuration::parse_canonical_option_label)
                .unwrap(),
        );
        (f, engine)
    }

    // Linux only: expects the Linux x86_64 host's --cpu k8 and k8-* output roots.
    #[cfg(target_os = "linux")]
    #[test]
    fn one_engine_analyzes_a_target_in_two_configurations() {
        let (_f, mut engine) = two_configuration_engine(
            "load('//r:defs.bzl', 'gen')\ngen(name='leaf')\ngen(name='top', tool=':leaf', dep=':leaf')\n",
            "",
            "",
        );
        let labels = engine.select_for_build(&["//:top".into()], "").unwrap();
        let (nodes, requested, _, _) = engine.plan_build(&labels).unwrap();
        let top = engine.configurations.top();
        let key = |name: &str, config| ConfiguredTargetKey::new(test_label(name), config);
        let exec = engine.exec_configurations[&key("//:top", top)];
        assert_ne!(exec, top);
        assert_eq!(engine.configurations.mnemonic(exec), "linux-opt-exec");
        // Separate actions: `L#n` in the top-level configuration,
        // `L[config8]#n` in the exec configuration; separate output roots,
        // so the producers of the two leaf outputs never conflict.
        let actions = nodes
            .iter()
            .map(|node| {
                (
                    node.action.id.clone(),
                    node.action.outputs[0].display().to_string(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let exec_leaf = format!("//:leaf[{}]#0", &exec.to_string()[..8]);
        assert_eq!(
            actions,
            BTreeMap::from([
                (
                    "//:leaf#0".to_owned(),
                    "bazel-out/k8-fastbuild/bin/leaf.txt".to_owned()
                ),
                (
                    exec_leaf.clone(),
                    "bazel-out/linux-opt-exec/bin/leaf.txt".to_owned()
                ),
                (
                    "//:top#0".to_owned(),
                    "bazel-out/k8-fastbuild/bin/top.txt".to_owned()
                ),
                // The workspace status nodes of every executing build
                // (N63 follow-up, BLOCKER 1).
                (
                    "BazelWorkspaceStatusAction#stable".to_owned(),
                    "bazel-out/stable-status.txt".to_owned()
                ),
                (
                    "BazelWorkspaceStatusAction#volatile".to_owned(),
                    "bazel-out/volatile-status.txt".to_owned()
                ),
            ])
        );
        // The consumer sees both configured leaves (its write content).
        let top_action = nodes
            .iter()
            .find(|node| node.action.id == "//:top#0")
            .unwrap();
        assert_eq!(
            top_action.action.write.as_ref().unwrap().content,
            b"bazel-out/linux-opt-exec/bin/leaf.txt bazel-out/k8-fastbuild/bin/leaf.txttc"
        );
        // The requested target's files: its output and both leaves'.
        assert_eq!(
            requested
                .iter()
                .map(|(requested, artifact)| {
                    assert_eq!(*requested, key("//:top", top));
                    artifact.exec.display().to_string()
                })
                .collect::<Vec<_>>(),
            [
                "bazel-out/k8-fastbuild/bin/top.txt",
                "bazel-out/linux-opt-exec/bin/leaf.txt",
                "bazel-out/k8-fastbuild/bin/leaf.txt"
            ]
        );
        // Toolchain contexts and registered toolchains per configuration.
        assert_eq!(
            {
                let mut keys = engine
                    .toolchain_contexts
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                keys.sort();
                keys
            },
            {
                let mut keys = vec![
                    key("//:leaf", top),
                    key("//:leaf", exec),
                    key("//:top", top),
                ];
                keys.sort();
                keys
            }
        );
        assert_eq!(
            engine
                .registered_toolchains
                .keys()
                .copied()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([top, exec])
        );
        assert!(engine.computing_toolchains.is_empty());
        // Exec of exec is the same configuration; nothing else was interned.
        assert_eq!(
            engine
                .configurations
                .intern_exec(exec, test_label("//p:linux"), &BTreeSet::new()),
            Ok(exec)
        );
    }

    /// The exec transition is computed once per (parent configuration,
    /// execution platform) (Engine::exec_transitions): every rule with exec
    /// edges in that configuration gets the memoized configuration (debug
    /// builds recompute it on each hit), exec of exec is the exec
    /// configuration itself, and a new top-level configuration clears it.
    #[test]
    fn exec_configurations_are_memoized_per_parent_and_platform() {
        let (_f, mut engine) = two_configuration_engine(
            "load('//r:defs.bzl', 'gen')\ngen(name='leaf')\ngen(name='a', tool=':leaf')\ngen(name='b', tool=':leaf')\ngen(name='top', tool=':a', dep=':b')\n",
            "",
            "",
        );
        let labels = engine.select_for_build(&["//:top".into()], "").unwrap();
        engine.plan_build(&labels).unwrap();
        let top = engine.configurations.top();
        let key = |name: &str, config| ConfiguredTargetKey::new(test_label(name), config);
        let exec = engine.exec_configurations[&key("//:top", top)];
        assert_ne!(exec, top);
        // `//:b` (top-level) and `//:a` (exec, through `//:top`'s tool).
        assert_eq!(engine.exec_configurations[&key("//:b", top)], exec);
        assert_eq!(engine.exec_configurations[&key("//:a", exec)], exec);
        let linux = test_label("//p:linux");
        assert_eq!(
            engine.exec_transitions,
            HashMap::from([((top, linux.clone()), exec), ((exec, linux), exec)])
        );
        engine.set_configuration(Configuration::default());
        assert!(engine.exec_transitions.is_empty());
    }

    /// N35 (docs/EXEC_GROUPS.md): each action runs in the exec group it
    /// chose (`exec_group = ...`, or under automatic exec groups the group
    /// of its `toolchain`), with that group's execution platform and
    /// combined exec properties (ExecGroupCollection.computeCombinedExecProperties:
    /// platform default, target default, platform group, target group); a
    /// `config.exec(exec_group = NAME)` edge uses the group's execution
    /// platform.
    #[test]
    fn actions_run_in_their_exec_groups_with_combined_properties() {
        let (f, mut engine) = two_configuration_engine(
            "load('//r:defs.bzl', 'eg', 'gen')\ngen(name='leaf')\neg(name='e', tool=':leaf', exec_properties={'k': 't', 'link.k': 'tl', 'link.only': 'o'})\n",
            "",
            "def _eg_impl(ctx):\n    outs = []\n    for name, kw in [('a', {}), ('b', {'exec_group': 'link'}), ('c', {'toolchain': '//tc:type'}), ('d', {'toolchain': None})]:\n        out = ctx.actions.declare_file(ctx.label.name + '.' + name)\n        ctx.actions.run_shell(outputs=[out], command='touch ' + out.path, **kw)\n        outs.append(out)\n    return [DefaultInfo(files=depset(outs))]\neg = rule(implementation=_eg_impl, toolchains=['//tc:type'], exec_groups={'link': exec_group()}, attrs={'_use_auto_exec_groups': attr.bool(default=True), 'tool': attr.label(cfg=config.exec(exec_group='link'))})\n",
        );
        f.write(
            "p/BUILD",
            "platform(name='linux', constraint_values=['//os:linux'], exec_properties={'p': 'v', 'link.p': 'vl', '//tc:type.p': 'va'}, visibility=['//visibility:public'])\n",
        );
        let labels = engine.select_for_build(&["//:e".into()], "").unwrap();
        engine.plan_build(&labels).unwrap();
        let top = engine.configurations.top();
        let key = ConfiguredTargetKey::new(test_label("//:e"), top);
        let pairs = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect::<Vec<_>>()
        };
        let execution = |index: usize| engine.action_executions[&format!("//:e#{index}")].clone();
        let expected =
            |group: &str, properties: &[(&str, &str)]| crate::exec_groups::ActionExecution {
                exec_group: group.to_owned(),
                platform: test_label("//p:linux"),
                properties: pairs(properties),
                constraints: execution(0).constraints.clone(),
                platform_properties: execution(0).platform_properties.clone(),
            };
        assert_eq!(
            execution(0),
            expected("default-exec-group", &[("p", "v"), ("k", "t")])
        );
        assert_eq!(
            execution(1),
            expected("link", &[("p", "vl"), ("k", "tl"), ("only", "o")])
        );
        assert_eq!(
            execution(2),
            expected("//tc:type", &[("p", "va"), ("k", "t")])
        );
        assert_eq!(
            execution(3),
            expected("default-exec-group", &[("p", "v"), ("k", "t")])
        );
        // The automatic exec group of //tc:type and the declared group.
        let groups = &engine.exec_group_contexts[&key];
        assert!(groups.use_auto_exec_groups);
        assert_eq!(
            groups
                .groups
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            ["link", "//tc:type"]
        );
        // config.exec(exec_group = "link"): the group's execution platform.
        let exec = engine.group_exec_configurations[&(key.clone(), "link".to_owned())];
        assert_eq!(
            engine
                .configurations
                .intern_exec(top, test_label("//p:linux"), &BTreeSet::new()),
            Ok(exec)
        );
        assert!(!engine.exec_configurations.contains_key(&key));
    }

    /// The registered-toolchain guards are per configuration: computing
    /// the top-level registry analyzes a registered target whose exec edge
    /// needs the exec configuration's registry, which is computed nested
    /// instead of being reported as a toolchain cycle.
    #[test]
    fn nested_exec_registries_are_not_toolchain_cycles() {
        let (_f, mut engine) = two_configuration_engine(
            "load('//r:defs.bzl', 'gen', 'plain')\nconfig_setting(name='opt', values={'compilation_mode': 'opt'})\ngen(name='leaf')\nplain(name='reg', tool=select({':opt': None, '//conditions:default': ':leaf'}))\ngen(name='top')\n",
            ", '//:reg'",
            "def _plain_impl(ctx):\n    return []\nplain = rule(implementation=_plain_impl, attrs={'tool': attr.label(cfg='exec')})\n",
        );
        let labels = engine.select_for_build(&["//:top".into()], "").unwrap();
        let error = engine.plan_build(&labels).unwrap_err();
        assert!(!error.contains("Misconfigured toolchains"), "{error}");
        assert!(
            error.contains("invalid registered toolchain '//:reg': target does not provide the DeclaredToolchainInfo provider"),
            "{error}"
        );
        assert!(engine.computing_toolchains.is_empty());
        // The exec configuration's registry was computed (nested) and kept.
        assert_eq!(engine.registered_toolchains.len(), 2);
    }

    #[test]
    fn cycles_through_exec_edges_print_each_configuration() {
        let (_f, mut engine) = two_configuration_engine(
            "load('//r:defs.bzl', 'gen')\ngen(name='a', tool=':b')\ngen(name='b', tool=':a')\n",
            "",
            "",
        );
        // The walk's maps after a failed analysis (the evaluator publishes
        // only what succeeded).
        engine.eval_mode = Some(eval::AnalysisMode::Walk);
        let labels = engine.select_for_build(&["//:a".into()], "").unwrap();
        let error = engine.plan_build(&labels).unwrap_err();
        let top = engine.configurations.top();
        let exec = engine.exec_configurations[&ConfiguredTargetKey::new(test_label("//:a"), top)];
        // The requested rule's untrimmed top-level key precedes its own.
        let untrimmed = engine.configurations.get(top).untrimmed_id();
        assert_ne!(untrimmed, top);
        assert!(
            error.ends_with(&format!(
                ": in gen rule //:b: cycle in dependency graph:\n    //:a ({untrimmed})\n    //:a ({top})\n.-> //:b ({exec})\n|   //:a ({exec})\n`-- //:b ({exec})"
            )),
            "{error}"
        );
        // A requested rule inside its own cycle: only the untrimmed key is
        // on the path.
        let (_f, mut engine) = two_configuration_engine(
            "load('//r:defs.bzl', 'gen')\ngen(name='a', dep=':b')\ngen(name='b', dep=':a')\n",
            "",
            "",
        );
        let labels = engine.select_for_build(&["//:a".into()], "").unwrap();
        let error = engine.plan_build(&labels).unwrap_err();
        let top = engine.configurations.top();
        let untrimmed = engine.configurations.get(top).untrimmed_id();
        assert!(
            error.ends_with(&format!(
                ": in gen rule //:a: cycle in dependency graph:\n    //:a ({untrimmed})\n.-> //:a ({top})\n|   //:b ({top})\n`-- //:a ({top})"
            )),
            "{error}"
        );
    }

    #[test]
    fn repository_patterns_and_native_build_keep_equal_packages_separate() {
        let f = Fixture::new();
        f.write("main/MODULE.bazel", "module(name='main')\nbazel_dep(name='dep',version='1',repo_name='alias')\nlocal_path_override(module_name='dep',path='../dep')\n");
        f.write("dep/MODULE.bazel", "module(name='dep')\n");
        let build =
            "genrule(name='copy',srcs=['in'],outs=['out'],cmd='cat $(location :in) > $@')\n";
        f.write("main/p/BUILD", build);
        f.write("dep/p/BUILD", build);
        f.write("main/p/in", "main contents");
        f.write("dep/p/in", "dependency contents");
        let mut engine = Engine::new(f.0.join("main"));
        let main = engine.select(&["//...".into()], "").unwrap();
        assert_eq!(
            main.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["//p:copy"]
        );
        let external = engine.select(&["@alias//p:all".into()], "").unwrap();
        assert_eq!(
            external.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["@@dep+//p:copy"]
        );
        for pattern in ["@alias//...", "@@dep+//p/..."] {
            assert_eq!(engine.select(&[pattern.into()], "").unwrap(), external);
        }
        let labels = main.into_iter().chain(external).collect::<Vec<_>>();
        let summary = engine.build(&labels, &f.0.join("cache")).unwrap();
        assert_eq!(summary.executed, 2);
        for (label, path) in summary.outputs {
            let expected = if label.repository.is_empty() {
                "main contents"
            } else {
                "dependency contents"
            };
            assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
        }
    }

    #[test]
    fn genrule_expansion_follows_command_resolver_context() {
        let srcs = vec![PathBuf::from("pkg/in")];
        let outs = vec![PathBuf::from("out/file")];
        let surface = crate::ctx_surface::CtxSurface {
            defines: vec![("SRCS".into(), "define".into()), ("D".into(), "d".into())],
            template_variables: vec![vec![("TOOL".into(), "$(D)/bin".into())]],
            ..Default::default()
        };
        let mut locations = crate::location_expander::LocationMap::default();
        locations.add(
            "//pkg:in",
            [File::new(FileData {
                path: "pkg/in".into(),
                short_path: "pkg/in".into(),
                owner: "//pkg:in".into(),
                is_source: true,
                is_directory: false,
                is_symlink: false,
            })],
        );
        let parse = |text: &str| Label::parse(text, "pkg");
        let expand = |command: &str, srcs: &[PathBuf]| {
            expand_genrule_command(
                command,
                srcs,
                &outs,
                Path::new("bazel-out/k8-fastbuild/bin/pkg"),
                &surface,
                &locations,
                &parse,
            )
            .unwrap()
        };
        assert_eq!(
            expand(
                "cat $< > $@; echo $$HOME $(SRCS) $(@D) $(TOOL) $(location :in) $(COMPILATION_MODE) $(RULEDIR)",
                &srcs
            ),
            Ok("cat pkg/in > out/file; echo $HOME pkg/in out d/bin pkg/in fastbuild bazel-out/k8-fastbuild/bin/pkg".to_owned())
        );
        for (command, message) in [
            (
                "$HOME",
                "'$HOME' syntax is not supported; use '$(HOME)' instead for \"Make\" variables, or escape the '$' as '$$' if you intended this for the shell",
            ),
            ("$(UNKNOWN)", "$(UNKNOWN) not defined"),
            ("$(nope :in)", "$(nope) not defined"),
            (
                "$(location :not_declared)",
                "label '//pkg:not_declared' in $(location) expression is not a declared prerequisite of this rule",
            ),
            ("$(SRCS", "unterminated variable reference"),
            ("$", "unterminated $"),
        ] {
            assert_eq!(expand(command, &srcs), Err(message.to_owned()), "{command}");
        }
        assert_eq!(
            expand("$<", &[]),
            Err("variable '$<' : no input file".to_owned())
        );
    }
}

fn resolve_rule_src_in(
    repositories: &RepositorySet,
    rule: &Rule,
    text: &str,
) -> Result<Label, String> {
    if matches!(rule.kind, RuleKind::Custom)
        || (rule.native.is_some() && (text.starts_with("//") || text.starts_with("@@")))
    {
        // Custom and native attributes were canonicalized during package evaluation.
        // In particular, //p:t here denotes main, even in an external rule.
        Label::parse_canonical(text)
    } else {
        // Native rules keep raw apparent-repository labels; Bazel's
        // attribute conversion never fails on a non-visible repository
        // (Label.parseWithPackageContext), only its package lookup does
        // (crate::label::unresolvable_package_message).
        repositories.parse_deferred(text, &rule.label.repository, &rule.label.package)
    }
}

fn package_input_labels_in(repositories: &RepositorySet, package: &Package) -> HashSet<Label> {
    let mut labels = HashSet::new();
    for rule in package.values().filter(|rule| {
        rule.macro_owner.is_none() && !matches!(rule.kind, RuleKind::PackageGroup(_))
    }) {
        labels.extend(
            rule.srcs
                .iter()
                .filter_map(|src| resolve_rule_src_in(repositories, rule, src).ok()),
        );
        if let Some(native) = &rule.native {
            labels.extend(native.input_labels.iter().cloned());
        }
        if let Some(custom) = &rule.custom {
            labels.extend(
                custom
                    .declaration
                    .builtin
                    .target
                    .input_labels
                    .iter()
                    .cloned(),
            );
            labels.extend(custom.declaration.configurable_labels.iter().cloned());
        }
        labels.extend(
            rule.package_metadata
                .iter()
                .filter_map(|text| Label::parse_canonical(text).ok()),
        );
    }
    labels.extend(package.macro_inputs.iter().cloned());
    labels
}

fn package_target_names_in(
    repositories: &RepositorySet,
    loaded: Option<&Package>,
    package: &PackageId,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Some(rules) = loaded else {
        return names;
    };
    names.extend(rules.exports.keys().map(|label| label.name.to_string()));
    names.extend(
        rules
            .macro_inputs
            .iter()
            .map(|label| label.name.to_string()),
    );
    for rule in rules.values() {
        names.insert(rule.label.name.to_string());
        names.extend(rule.outs.iter().cloned());
        if rule.macro_owner.is_some() || matches!(rule.kind, RuleKind::PackageGroup(_)) {
            continue;
        }
        let mut labels = rule
            .srcs
            .iter()
            .filter_map(|src| resolve_rule_src_in(repositories, rule, src).ok())
            .collect::<Vec<_>>();
        if let Some(native) = &rule.native {
            labels.extend(native.input_labels.iter().cloned());
        }
        if let Some(custom) = &rule.custom {
            labels.extend(
                custom
                    .declaration
                    .builtin
                    .target
                    .input_labels
                    .iter()
                    .cloned(),
            );
            labels.extend(custom.declaration.configurable_labels.iter().cloned());
        }
        labels.extend(
            rule.package_metadata
                .iter()
                .filter_map(|text| Label::parse_canonical(text).ok()),
        );
        names.extend(
            labels
                .into_iter()
                .filter(|label| label.package_id() == *package)
                .map(|label| label.name.to_string()),
        );
    }
    names
}

fn no_such_target_in(
    repositories: &RepositorySet,
    loaded: Option<&Package>,
    label: &Label,
) -> Result<String, String> {
    let root = repositories.root(&label.repository)?;
    let Ok(build) = workspace::package_build_file(root, &label.package) else {
        // Without a BUILD file path, the succinct form (Package.java:348-350).
        return Ok(format!(
            "no such target '{}': target '{}' not declared in package '{}'",
            crate::rule_declarations::canonical_form(label),
            label.name,
            label.package
        ));
    };
    let directory = root.join(&label.package);
    let candidate = directory.join(&label.name);
    let build_name = build
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let relative_build = if label.package.is_empty() {
        build_name
    } else {
        format!("{}/{build_name}", label.package)
    };
    let suggestion = if label.name == "*" {
        String::new()
    } else if crate::observed_fs::is_dir(&candidate) {
        format!(
            "; however, a source directory of this name exists.  (Perhaps add 'exports_files([\"{}\"])' to {relative_build}, or define a filegroup?)",
            label.name
        )
    } else if crate::observed_fs::exists(&candidate) {
        format!(
            "; however, a source file of this name exists.  (Perhaps add 'exports_files([\"{}\"])' to {relative_build}?)",
            label.name
        )
    } else {
        suggest_targets(
            &label.name,
            &package_target_names_in(repositories, loaded, &label.package_id()),
        )
    };
    Ok(format!(
        "no such target '{}': target '{}' not declared in package '{}' defined by {}{suggestion}",
        crate::rule_declarations::canonical_form(label),
        label.name,
        label.package,
        build.display()
    ))
}

fn source_target_in(
    repositories: &RepositorySet,
    label: &Label,
    probes: &mut dyn SourceProbes,
    side: &mut SourceSide,
) -> Result<(PathBuf, bool), String> {
    source_target_with(repositories, label, probes, side, &mut |repository| {
        repositories.link_policy(repository)
    })
}

/// [`source_target_in`] with the link policy of a symlinked source's
/// repository from `link_policy` (RepositorySet::link_policy canonicalizes
/// the blocked prefixes and the store on every call: a T3 job asks once
/// per repository).
fn source_target_with(
    repositories: &RepositorySet,
    label: &Label,
    probes: &mut dyn SourceProbes,
    side: &mut SourceSide,
    link_policy: &mut dyn FnMut(&str) -> crate::source_links::LinkPolicy,
) -> Result<(PathBuf, bool), String> {
    let repository_root = repositories.root(&label.repository)?.to_path_buf();
    let package_dir = repository_root.join(&label.package);
    // A source name with a lone (non-UTF-8) byte escape: Bazel 9.3 reads
    // source files through java.io, which cannot name that byte, so the
    // file is an input in error at execution even when it exists (paired
    // probe, docs/LABEL_SYNTAX.md). Native: a missing input file.
    if crate::bazel_bytes::has_lone_bytes(&label.name) {
        let full = package_dir.join(&label.name);
        side.missing.push((full.clone(), label.clone()));
        return Ok((full, true));
    }
    // `:.` names the package directory itself (skylib's `srcs = ["."]`):
    // a valid target name (LabelValidator allows `.` as the whole name) and,
    // as an input file, the package's own directory: a source directory
    // whose path is the package path (PathFragment normalizes `pkg/.`).
    if label.name == "." {
        side.directories.push((package_dir.clone(), label.clone()));
        return Ok((package_dir, true));
    }
    let ignored = repositories.ignored_subdirectories(&label.repository)?;
    let mut path = package_dir.clone();
    let mut relative = label.package.to_string();
    let mut linked = false;
    let mut last_metadata = None;
    let parts: Vec<_> = Path::new(&label.name).components().collect();
    if parts
        .iter()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!("unsafe source label {label}"));
    }
    // Directories on the way are probed once per invocation: many source
    // files share them. While recording, a hit replays what the probe
    // observed (into the lookup's frame or the recorder).
    let recording = crate::observed_fs::recording();
    for (i, component) in parts.iter().enumerate() {
        path.push(component.as_os_str());
        if !relative.is_empty() {
            relative.push('/');
        }
        relative.push_str(&component.as_os_str().to_string_lossy());
        if i + 1 < parts.len() {
            let known = probes
                .get(&label.repository, &path)
                .filter(|probe| probe.recorded.is_some() == recording);
            let found = match known {
                Some(probe) => {
                    if let Some(observed) = &probe.recorded {
                        crate::observed_fs::replay_some(observed.as_ref());
                    }
                    probe.found
                }
                None => {
                    let probe = || match crate::observed_fs::symlink_metadata(&path) {
                        Ok(metadata) => DirProbe::Dir {
                            symlink: metadata.file_type().is_symlink(),
                            boundary: ignored.matching_entry(&relative).is_none()
                                && !crate::ignored::is_deleted_directory(&path)
                                && crate::label::is_valid_package_name(&relative)
                                && (crate::observed_fs::is_file(path.join("BUILD.bazel"))
                                    || crate::observed_fs::is_file(path.join("BUILD"))),
                        },
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            DirProbe::Missing
                        }
                        Err(error) => DirProbe::Error(error.to_string()),
                    };
                    let (found, recorded) = if recording {
                        let (found, observed) = crate::observed_fs::capture(probe);
                        (found, Some(observed))
                    } else {
                        (probe(), None)
                    };
                    probes.put(
                        &label.repository,
                        path.clone(),
                        SourceDirProbe {
                            found: found.clone(),
                            recorded,
                        },
                    );
                    found
                }
            };
            match found {
                DirProbe::Missing => {
                    let full = package_dir.join(&label.name);
                    side.missing.push((full.clone(), label.clone()));
                    return Ok((full, true));
                }
                DirProbe::Error(error) => {
                    return Err(format!("no target or source {label}: {error}"));
                }
                DirProbe::Dir { boundary: true, .. } => {
                    return Err(format!(
                        "{label} crosses a package boundary at {}",
                        path.display()
                    ));
                }
                DirProbe::Dir { symlink, .. } => linked |= symlink,
            }
            continue;
        }
        let metadata = match crate::observed_fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            // A declared (assumed) input file is a target whether or not
            // the file exists (Package.java:893-920); a missing file only
            // fails when an action or the build request needs it
            // (skyframe/ArtifactFunction.java:79-90).
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let full = package_dir.join(&label.name);
                side.missing.push((full.clone(), label.clone()));
                return Ok((full, true));
            }
            Err(error) => return Err(format!("no target or source {label}: {error}")),
        };
        // Bazel follows source symlinks (docs/ARCHIVE_SYMLINKS.md); package
        // boundaries below stay checked on the logical label path.
        linked |= metadata.file_type().is_symlink();
        if i + 1 == parts.len() {
            last_metadata = Some(metadata);
        }
        // An invalid package name is no package (PackageLookupFunction
        // .java:91-96), so no boundary either.
        if i + 1 < parts.len()
            && ignored.matching_entry(&relative).is_none()
            && !crate::ignored::is_deleted_directory(&path)
            && crate::label::is_valid_package_name(&relative)
            && (crate::observed_fs::is_file(path.join("BUILD.bazel"))
                || crate::observed_fs::is_file(path.join("BUILD")))
        {
            return Err(format!(
                "{label} crosses a package boundary at {}",
                path.display()
            ));
        }
    }
    if linked {
        let relative = Path::new(&label.package).join(&label.name);
        // Links may continue into a repository already materialized in
        // this invocation, or (repository-rule-generated repositories
        // only) a host path; reads only (source_links::LinkPolicy).
        let policy = link_policy(&label.repository);
        match crate::source_links::resolve_with_policy(&repository_root, &relative, &policy)
            .map_err(|error| format!("source {label}: {error}"))?
        {
            crate::source_links::Resolution::Resolved(resolved) => path = resolved,
            // A dangling source symlink is a missing input file, like a
            // declared source that does not exist.
            crate::source_links::Resolution::Missing(missing) => {
                side.missing.push((missing.clone(), label.clone()));
                return Ok((missing, false));
            }
        }
    }
    // A source directory is an input file target too, matched by name
    // like any file (Package.java:893-920, RuleContext.java:1865); only
    // its use as an action input or requested output is not modelled.
    // No link on the way: the last component's lstat is the stat
    // `is_dir`/`is_file` would make (outside a recording, which
    // observes those stats themselves).
    let known = last_metadata.filter(|_| !linked && !crate::observed_fs::recording());
    let is_dir = match &known {
        Some(metadata) => metadata.is_dir(),
        None => crate::observed_fs::is_dir(&path),
    };
    if is_dir {
        side.directories.push((path.clone(), label.clone()));
        return Ok((path, !linked));
    }
    let is_file = match &known {
        Some(metadata) => metadata.is_file(),
        None => crate::observed_fs::is_file(&path),
    };
    if !is_file {
        return Err(format!("source is not a regular file: {label}"));
    }
    Ok((path, !linked))
}

/// What a source-file lookup records besides its result: missing input
/// files and source directories (linearizer-only maps; order-free).
#[derive(Default, Debug, Clone)]
pub(crate) struct SourceSide {
    pub(crate) missing: Vec<(PathBuf, Label)>,
    pub(crate) directories: Vec<(PathBuf, Label)>,
}

impl SourceSide {
    pub(crate) fn apply(
        self,
        missing: &mut BTreeMap<PathBuf, Label>,
        directories: &mut BTreeMap<PathBuf, BTreeSet<Label>>,
    ) {
        for (path, label) in self.missing {
            missing.insert(path, label);
        }
        for (path, label) in self.directories {
            directories.entry(path).or_default().insert(label);
        }
    }
}

/// The source-directory probe cache (`Engine::source_dir_probes`; the
/// evaluator's shared one).
/// Keyed by the label's repository, then the directory: a directory's
/// boundary depends on its repository's ignore list (a local repository
/// nested in the workspace is reached under both).
pub(crate) trait SourceProbes {
    fn get(&self, repository: &str, path: &Path) -> Option<SourceDirProbe>;
    fn put(&mut self, repository: &str, path: PathBuf, probe: SourceDirProbe);
}

/// The probes by repository and directory.
pub(crate) type SourceProbeMap = HashMap<String, HashMap<PathBuf, SourceDirProbe>>;

impl SourceProbes for SourceProbeMap {
    fn get(&self, repository: &str, path: &Path) -> Option<SourceDirProbe> {
        HashMap::get(self, repository)?.get(path).cloned()
    }
    fn put(&mut self, repository: &str, path: PathBuf, probe: SourceDirProbe) {
        self.entry(repository.to_owned())
            .or_default()
            .insert(path, probe);
    }
}

/// One package load attempt (`Engine::load_package_attempt`).
pub(crate) fn load_package_attempt_in(
    repositories: &Arc<RepositorySet>,
    package: &PackageId,
) -> package::LoadUnit {
    let guard = std::env::var_os("BAZEL_RS_LOADING_NO_DEMAND")
        .is_some()
        .then(crate::repository_demand::no_demand);
    let unit = package::evaluate_load_unit(repositories.clone(), package);
    drop(guard);
    unit
}

/// What committing a load unit does besides the engine's maps, in order
/// (`settle_load_unit`).
pub(crate) enum LoadStep {
    /// Emit these print events (`Engine::emit_load_prints`).
    Prints(Vec<crate::loading::LoadPrintEvent>),
    /// The package is committed (`track_package_printed`; `true`: its
    /// BUILD file printed).
    Committed(bool),
    /// The load failed with a package with errors: the targets declared
    /// before the failure (`LoadUnit::partial`; only `query` commits them,
    /// `Engine::keep_packages_in_error`).
    InError(Arc<Package>),
}

/// [`Engine::commit_load_unit`] without the engine's writes: the unit's
/// roots and observations are committed, an inline-rerun sentinel re-runs
/// the load through `rerun` (where demand may fetch), and the print and
/// commit steps come back in the sequential engine's order with the
/// loaded package (to validate and commit) or the error.
pub(crate) fn settle_load_unit(
    repositories: &Arc<RepositorySet>,
    package: &PackageId,
    unit: package::LoadUnit,
    rerun: impl FnOnce() -> package::LoadUnit,
) -> (Vec<LoadStep>, Result<Package, String>) {
    let package::LoadUnit {
        result,
        prints: unit_prints,
        roots,
        observations,
        profiled,
        partial,
    } = unit;
    let mut steps = Vec::new();
    // The roots this load obtained on a worker count as materialized
    // from its commit on, as at the sequential engine's load (W6
    // review F2), and what it observed reaches the analysis snapshot's
    // recording here (W6R); an aborted unit's are the inline re-run's
    // to note and observe.
    if !result
        .as_ref()
        .is_err_and(|error| crate::repository_demand::is_inline_rerun_sentinel(error))
    {
        repositories.note_committed_roots(&roots);
        crate::observed_fs::commit(observations);
        // (--profile: the committed load's span; an aborted attempt's is
        // dropped, its inline re-run records its own.)
        if let Some(span) = profiled {
            span.commit();
        }
    }
    let printed = |prints: &[crate::loading::LoadPrintEvent]| {
        prints
            .iter()
            .any(|event| matches!(event, crate::loading::LoadPrintEvent::Build(_)))
    };
    let (rules, prints) = match result {
        Ok(rules) => (rules, unit_prints),
        Err(error) => {
            if crate::repository_demand::is_inline_rerun_sentinel(&error) {
                // An inline-rerun sentinel: the no-demand guard (a
                // worker, review §1.2) or a parallel `.bzl` wait-cycle
                // abort (N62). The module events (evaluated lines and
                // cache-hit markers) are emitted now — the modules are
                // cached and never evaluate again — while the BUILD
                // lines are dropped with the aborted evaluation; the
                // inline re-run reproduces the sequential output, fetch
                // output and genuine cycle messages included.
                let module_events = unit_prints
                    .into_iter()
                    .filter(|event| !matches!(event, crate::loading::LoadPrintEvent::Build(_)))
                    .collect();
                steps.push(LoadStep::Prints(module_events));
                let mut retried = rerun();
                repositories.note_committed_roots(&retried.roots);
                crate::observed_fs::commit(std::mem::take(&mut retried.observations));
                if let Some(span) = retried.profiled.take() {
                    span.commit();
                }
                return match retried.result {
                    Ok(rules) => {
                        steps.push(LoadStep::Committed(printed(&retried.prints)));
                        steps.push(LoadStep::Prints(retried.prints));
                        (steps, Ok(rules))
                    }
                    Err(error) => {
                        steps.push(LoadStep::Prints(retried.prints));
                        if let Some(partial) = retried.partial {
                            steps.push(LoadStep::InError(partial));
                        }
                        // A wait-cycle abort on the inline re-run is
                        // not spurious: nothing is left to wait for,
                        // so the demand is a genuine cycle (an
                        // extension loading the very module being
                        // evaluated). Report it as the load cycle it
                        // is — the raw sentinel never reaches the
                        // user (N62 follow-up).
                        let error = if crate::repository_demand::is_parallel_bzl_cycle(&error) {
                            format!(
                                "load cycle: //{} (a module demanded while already being evaluated)",
                                package.package
                            )
                        } else {
                            error
                        };
                        (steps, Err(error))
                    }
                };
            }
            steps.push(LoadStep::Prints(unit_prints));
            if let Some(partial) = partial {
                steps.push(LoadStep::InError(partial));
            }
            return (steps, Err(error));
        }
    };
    steps.push(LoadStep::Committed(printed(&prints)));
    steps.push(LoadStep::Prints(prints));
    (steps, Ok(rules))
}

/// The loading services a registration pattern expansion uses
/// (`Engine::expand_registration_patterns`; the evaluator's nodes).
trait RegistrationLoader {
    fn repositories(&self) -> &Arc<RepositorySet>;
    /// Load (commit) a package.
    fn load(&mut self, package: &PackageId) -> Result<Arc<Package>, String>;
    /// Look a target up (its existence).
    fn lookup(&mut self, label: &Label) -> Result<(), String>;
    fn warn(&mut self, warning: String);
    /// The labels one pattern expanded to (scheduling only).
    fn found(&mut self, labels: &[Label]) {
        let _ = labels;
    }
}

struct EngineLoader<'a>(&'a mut Engine);

impl RegistrationLoader for EngineLoader<'_> {
    fn repositories(&self) -> &Arc<RepositorySet> {
        &self.0.repositories
    }
    fn load(&mut self, package: &PackageId) -> Result<Arc<Package>, String> {
        self.0.load_package(package)?;
        Ok(Arc::clone(&self.0.packages[package]))
    }
    fn lookup(&mut self, label: &Label) -> Result<(), String> {
        self.0.target(label).map(|_| ())
    }
    fn warn(&mut self, warning: String) {
        self.0.warnings.push(warning);
    }
}

/// TargetPatternUtil.expandTargetPatterns of registrations
/// (`Engine::expand_registration_patterns`) over `loader`.
fn expand_registration_patterns_in(
    loader: &mut dyn RegistrationLoader,
    patterns: &[(String, String)],
    kind: Registration,
) -> Result<Vec<Label>, ResolutionError> {
    let mut labels: Vec<Label> = Vec::new();
    // The labels already in `labels`: first-copy dedupe in O(1) per
    // label (a linear `labels.contains` was quadratic in the number of
    // registered toolchains).
    let mut seen: HashSet<Label> = HashSet::new();
    for (repository, pattern) in patterns {
        let invalid = |message: String| {
            ResolutionError::Toolchain(match kind {
                Registration::Toolchain => {
                    crate::toolchains::invalid_registered_toolchain(pattern, &message)
                }
                // InvalidExecutionPlatformLabelException (:262-275).
                Registration::ExecutionPlatform => {
                    format!("invalid registered execution platform '{pattern}': {message}")
                }
            })
        };
        if pattern.starts_with('-') {
            return Err(ResolutionError::Propagated(format!(
                "negative {} registration pattern {pattern:?} is not implemented in the native profile",
                kind.noun()
            )));
        }
        // An unknown apparent repository fails the whole analysis, not
        // the toolchain resolution (paired capture
        // B1/extra_extra_toolchains_nope_x): `Analysis of target 'L'
        // failed; build aborted: No repository visible as '@R' from main
        // repository` (RepositoryFetchFunction.java:149-153,
        // RepositoryName.getContextRepoDisplayString, :251-258).
        let parse = |loader: &dyn RegistrationLoader, text: &str| {
            loader
                .repositories()
                .parse(text, repository, "")
                .map_err(
                    |error| match unknown_apparent_repository(text, repository, &error) {
                        Some(message) => ResolutionError::Aborted(message),
                        None => invalid(error),
                    },
                )
        };
        let (base, wildcard) = match pattern.rsplit_once(':') {
            Some((base, "all")) => (base, true),
            // HAS_PLATFORM_INFO reads the associated rule null-safely:
            // file targets are dropped like any non-platform target.
            Some((base, "*" | "all-targets")) if kind == Registration::ExecutionPlatform => {
                (base, true)
            }
            // FilteringPolicies.RuleTypeFilter.shouldRetain
            // (pkgcache/FilteringPolicies.java:120) dereferences the
            // associated rule of every target, so Bazel 9.3 crashes with
            // a NullPointerException on the package's file targets (paired
            // capture B1/extra_extra_toolchains_names, exit 37).
            Some((_, kind @ ("*" | "all-targets"))) => {
                return Err(ResolutionError::Propagated(format!(
                    "toolchain registration pattern '{pattern}' (the :{kind} wildcard) is not implemented in the native profile: Bazel 9.3 crashes expanding it (NullPointerException in FilteringPolicies.RuleTypeFilter.shouldRetain, pkgcache/FilteringPolicies.java:120)"
                )));
            }
            _ => (pattern.as_str(), false),
        };
        let found = if base == "..." || base.ends_with("/...") {
            // TargetPattern.TargetsBelowDirectory: `//...` and `@r//...`
            // keep their `//`, other directories drop the trailing `/`
            // (as select_filtered).
            let prefix = base.strip_suffix("...").unwrap_or_default();
            let directory = if prefix.is_empty() || prefix.ends_with("//") {
                prefix
            } else {
                prefix.strip_suffix('/').unwrap_or(prefix)
            };
            let context = parse(loader, &format!("{directory}:__pattern__"))?;
            let ignored = loader
                .repositories()
                .ignored_subdirectories(&context.repository)
                .map_err(invalid)?;
            // A directory inside an ignored directory warns and yields no
            // targets (TargetPattern.TargetsBelowDirectory.eval; the
            // warning of select_filtered, docs/IGNORED_DIRECTORIES.md).
            if let Some(entry) = ignored.matching_entry(&context.package) {
                loader.warn(format!(
                    "Pattern '{pattern}' was filtered out by ignored directory '{entry}'"
                ));
                continue;
            }
            let ignored = ignored.filter_for_directory(&context.package);
            let root = loader
                .repositories()
                .root(&context.repository)
                .map_err(invalid)?
                .to_path_buf();
            let mut packages = if crate::observed_fs::is_dir(root.join(&context.package)) {
                workspace::discover_packages_skipping(
                    &root,
                    &context.package,
                    &ignored,
                    &loader
                        .repositories()
                        .link_policy(&context.repository)
                        .blocked,
                )
                .map_err(invalid)?
            } else {
                Vec::new()
            };
            // RecursivePackageProviderBackedTargetPatternResolver.java:326-329.
            if packages.is_empty() {
                return Err(invalid(format!(
                    "no targets found beneath '{}'",
                    context.package
                )));
            }
            packages.sort_by(|a, b| subpackages_first(a, b));
            let mut found = Vec::new();
            for package in packages {
                let id = PackageId {
                    repository: context.repository.to_string(),
                    package,
                };
                let package = loader.load(&id).map_err(invalid)?;
                found.extend(package_registration_rules(&package, kind));
            }
            found
        } else if wildcard {
            let id = parse(loader, &format!("{base}:all"))?.package_id();
            // TargetPatternResolverUtil.getParsingErrorMessage
            // (pkgcache/TargetPatternResolverUtil.java:33-39).
            let package = loader
                .load(&id)
                .map_err(|error| invalid(format!("while parsing '{pattern}': {error}")))?;
            package_registration_rules(&package, kind)
        } else {
            let label = parse(loader, pattern)?;
            loader.lookup(&label).map_err(invalid)?;
            vec![label]
        };
        if kind == Registration::Toolchain {
            loader.found(&found);
        }
        for label in found {
            if !seen.contains(&label) {
                seen.insert(label.clone());
                labels.push(label);
            }
        }
    }
    Ok(labels)
}

/// The rules of a loaded package a registration wildcard keeps, by
/// name: `toolchain` rules, or those with PlatformInfo.
fn package_registration_rules(package: &Package, kind: Registration) -> Vec<Label> {
    package
        .values()
        .filter(|rule| match kind {
            Registration::Toolchain => matches!(rule.kind, RuleKind::Native("toolchain")),
            Registration::ExecutionPlatform => has_platform_info(rule),
        })
        .map(|rule| rule.label.clone())
        .collect()
}

/// A test_suite's implicit tests (`Engine::implicit_tests`) in its loaded
/// package.
fn implicit_tests_in(package: Option<&Package>, suite: &Rule) -> Vec<Label> {
    use crate::test_command::{matches_filters, sort_tags_by_sense};
    let Some(native) = &suite.native else {
        return Vec::new();
    };
    if !native.labels("tests").is_empty() {
        return Vec::new();
    }
    let Some(package) = package else {
        return Vec::new();
    };
    let (required, excluded) = sort_tags_by_sense(&native.tags);
    let mut tests: Vec<Label> = package
        .values()
        .filter(|rule| !rule.is_manual())
        .filter(|rule| {
            test_suite_filter_tags(rule)
                .is_some_and(|tags| matches_filters(&tags, &required, &excluded, true))
        })
        .map(|rule| rule.label.clone())
        .collect();
    tests.sort();
    tests
}

/// The output checks of `Engine::commit_loaded_package`.
fn validate_package_outputs(
    repositories: &RepositorySet,
    package: &PackageId,
    rules: &Package,
) -> Result<(), String> {
    let ignored = repositories.ignored_subdirectories(&package.repository)?;
    for rule in rules.values() {
        for out in &rule.outs {
            let root = repositories.root(&package.repository)?;
            validate_output_directory_in(root, package, out, &ignored)
                .map_err(|error| located(rule.location.as_deref(), error))?;
            rule.label.with_name(out)?;
        }
    }
    Ok(())
}

/// An aspect definition's load (`Engine::aspect_definition` on a registry
/// miss): the definition (`None`: the identity resolves nothing) and the
/// load's print events (emitted by the caller, also on failure).
#[allow(clippy::type_complexity)]
fn load_aspect_definition(
    repositories: &Arc<RepositorySet>,
    identity: &str,
    allow_private: bool,
) -> (
    Result<Option<crate::aspects::AspectDefinition>, String>,
    Vec<crate::loading::LoadPrintEvent>,
) {
    // The native ValidateTarget (rules/core/ValidateTarget.java): a
    // non-recursive aspect that promotes `_validation` outputs to
    // `_validation_top_level`. Its application is computed natively;
    // the implementation slot stays an unused marker.
    if identity == crate::aspects::VALIDATION_ASPECT_IDENTITY {
        let declaration = crate::rule_declarations::AspectDeclaration {
            attr_aspects: Some(Vec::new()),
            ..Default::default()
        };
        return (
            Ok(Some(crate::aspects::AspectDefinition {
                identity: identity.to_owned(),
                definition_label: crate::label::Label::parse_canonical("//:validate.bzl")
                    .expect("static label parses"),
                exported_name: identity.to_owned(),
                declaration,
                value: starlark::environment::Module::with_temp_heap(|module| {
                    module.set("__impl", starlark::values::Value::new_none());
                    module
                        .freeze()
                        .expect("None freezes")
                        .get("__impl")
                        .expect("__impl was set")
                }),
                parameters: BTreeMap::new(),
                top_level: false,
                descriptor: identity.to_owned(),
                computed_attr_aspects: None,
                computed_toolchains_aspects: None,
            })),
            Vec::new(),
        );
    }
    // StarlarkAspectClass: `{extension label}%{exported name}`, split at
    // the LAST '%' of the identity.
    let Some((extension, name)) = identity.rsplit_once('%') else {
        return (Ok(None), Vec::new());
    };
    let label = match repositories.parse(extension, "", "") {
        Ok(label) => label,
        Err(error) => {
            return (
                Err(format!("Invalid aspect '{identity}': {error}")),
                Vec::new(),
            );
        }
    };
    // A BUILD-phase load of the shared `.bzl` cache (its invariant, W6
    // review F1): a phase-1 prefetch worker may have evaluated the
    // module already, for a package the build may never commit. The
    // load's print events replay here like a load unit's at its commit
    // — the lines of a module it evaluated, or the stored lines of a
    // cache hit not emitted yet — also when the load fails, so the
    // lines print once, at this sequential point, whoever evaluated the
    // module first.
    let prints = crate::loading::LoadPrints::default();
    let loaded = crate::loading::load_shared_definition_any_in(
        repositories.clone(),
        &label,
        name,
        &repositories.build_phase_globals().1,
        !allow_private,
        &prints,
    );
    let prints = prints.take();
    let loaded = match loaded {
        Ok(loaded) => loaded,
        Err(error) => return (Err(error), prints),
    };
    let Some(aspect) = crate::rule_declarations::Aspect::from_value(loaded.value.value()) else {
        return (Err(format!("{name} from {label} is not an aspect")), prints);
    };
    let definition = crate::aspects::AspectDefinition {
        identity: identity.to_owned(),
        definition_label: label,
        exported_name: name.to_owned(),
        declaration: aspect.declaration.clone(),
        value: loaded.value,
        parameters: BTreeMap::new(),
        top_level: false,
        descriptor: identity.to_owned(),
        computed_attr_aspects: None,
        computed_toolchains_aspects: None,
    };
    (Ok(Some(definition)), prints)
}
