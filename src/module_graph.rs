//! Bzlmod registry discovery and minimal version selection.
//!
//! Discovery reads every reachable requested MODULE version before selection;
//! selection upgrades by module name (Bazel 9.3 compatibility levels are no-ops), rewrites edges,
//! and prunes unreachable modules. Git overrides materialize during discovery;
//! extensions are never executed. Nodep discovery reaches a fixed point before MVS and multiple-
//! version snapping; nodep-only reachability validates but does not retain repos.
//! This graph projects root-owned patches onto registry MODULE files, but never
//! materializes registry sources or executes patch commands.
//! Remote registry reads require explicit lockfile-off opt-in; no lockfiles are read
//! or written. The default profile covers explicit deps; the opt-in Bazel 9.3
//! profile evaluates the genuine embedded bazel_tools MODULE and its full closure.
//!
//! Semantics: https://bazel.build/external/module#version-selection
//! Relaxed versions: https://bazel.build/external/module#version_format
use crate::bzlmod::{
    self, BuiltinInjection, Dependency, EvaluationContext, ModuleFile, ModuleOverride, ModuleRole,
};
use crate::git_source::{self, GitSpec, GitTree};
use crate::patch_inputs::{self, LocalPatchPlan};
use crate::registry::Registry;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

const MAX_DISCOVERED_MODULES: usize = 10_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BuiltinProfile {
    #[default]
    ExplicitModules,
    Bazel93Builtins,
}

impl BuiltinProfile {
    fn injection(self, key: &Key) -> BuiltinInjection {
        match (self, key) {
            // The built-in name is reserved in every module but bazel_tools
            // itself (ModuleThreadContext.buildModule, :383-401); this profile
            // just never records the implicit dependency edge.
            (Self::ExplicitModules, Key::Module { name, .. }) if name == "bazel_tools" => {
                BuiltinInjection::Disabled
            }
            (Self::ExplicitModules, _) => BuiltinInjection::ReserveBazelTools,
            (Self::Bazel93Builtins, Key::Module { name, .. }) if name == "bazel_tools" => {
                BuiltinInjection::ActualBazelTools
            }
            (Self::Bazel93Builtins, _) => BuiltinInjection::AppendBazelTools,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolverOptions {
    /// Registry roots, searched in order. The library default is empty; the
    /// CLI supplies Bazel's default https://bcr.bazel.build/ without --registry.
    pub registries: Vec<Registry>,
    pub ignore_dev_dependencies: bool,
    pub builtin_profile: BuiltinProfile,
    /// Remote CLI resolution requires explicitly disabling unsupported lockfiles.
    pub allow_remote: bool,
    /// `--incompatible_disable_starlark_host_transitions` (a Starlark
    /// semantics option, packages/semantics/BuildLanguageOptions.java:590-598;
    /// default false): `attr.*(cfg = "host")` fails at .bzl evaluation
    /// (analysis/starlark/StarlarkAttrModule.java:520-531).
    pub disable_starlark_host_transitions: bool,
    /// `--noincompatible_disallow_empty_glob` (a Starlark semantics option,
    /// packages/semantics/BuildLanguageOptions.java:436-449; default: the
    /// flag is true, so this is false): the default of `glob(allow_empty)`
    /// (StarlarkNativeModule.java:108-117).
    pub allow_empty_glob: bool,
    /// `--incompatible_config_setting_private_default_visibility`
    /// (pkgcache/PackageOptions.java:132-143, default false): a
    /// `config_setting` without `visibility` gets the package default
    /// visibility instead of public (Rule.getDefaultVisibility,
    /// packages/Rule.java:694-710).
    pub config_setting_private_default_visibility: bool,
    /// `--incompatible_no_implicit_file_export` (a Starlark semantics
    /// option, packages/semantics/BuildLanguageOptions.java:485-494;
    /// default false): source files not named by `exports_files` are
    /// package private (Package.createAssumedInputFiles, :893-960).
    pub no_implicit_file_export: bool,
    /// The Java Starlark semantics options read by
    /// `java_common.internal_DO_NOT_USE()` (JavaStarlarkCommon.java:383-402):
    /// `--experimental_google_legacy_api`
    /// (packages/semantics/BuildLanguageOptions.java:313-321),
    /// `--incompatible_java_info_merge_runtime_module_flags` (:559-567) and
    /// `--incompatible_disable_non_executable_java_binary` (:653-660), all
    /// default false and accepted by every loading command.
    pub java_semantics: JavaSemantics,
    /// Registry access of this invocation: lockfile hashes, the registry
    /// file cache and the per-URL memo. The default reads directly.
    pub registry_session: crate::registry_session::SessionHandle,
    /// `--experimental_isolated_extension_usages` (a Starlark semantics
    /// option, packages/semantics/BuildLanguageOptions.java:278-286; default
    /// false): enables `use_extension(isolate = ...)` in every MODULE.bazel
    /// (bazel/bzlmod/ModuleFileGlobals.java:436-449).
    pub isolated_extension_usages: bool,
    /// `--check_direct_dependencies` (RepositoryOptions.java:305-319,
    /// default `warning`): whether the root module's direct dependencies
    /// must resolve to the versions it requests.
    pub check_direct_dependencies: CheckDirectDeps,
}

/// RepositoryOptions.CheckDirectDepsMode (:388-399).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckDirectDeps {
    Off,
    #[default]
    Warning,
    Error,
}

impl CheckDirectDeps {
    /// The EnumConverter (case-insensitive) of `--check_direct_dependencies`.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "warning" => Ok(Self::Warning),
            "error" => Ok(Self::Error),
            _ => Err(format!(
                "Not a valid direct deps check mode: '{value}' (should be off, warning or error)"
            )),
        }
    }
}

/// [`ResolverOptions::java_semantics`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JavaSemantics {
    pub google_legacy_api: bool,
    pub java_info_merge_runtime_module_flags: bool,
    pub disable_non_executable_java_binary: bool,
    /// `--experimental_cc_shared_library` (BuildLanguageOptions.java,
    /// default false), read by `cc_common.check_experimental_cc_shared_library()`
    /// (CcModule.java:156-159): rules_cc's cc_shared_library rejects
    /// `static_deps` and cc_binary/cc_test `dynamic_deps` checks it.
    pub experimental_cc_shared_library: bool,
}

impl ResolverOptions {
    pub fn validate_registries(&self) -> Result<(), String> {
        for registry in &self.registries {
            self.validate_registry(registry)?;
        }
        Ok(())
    }

    fn validate_registry(&self, registry: &Registry) -> Result<(), String> {
        if registry.local_path().is_none() && !self.allow_remote {
            return Err(format!(
                "--lockfile_mode=off is required for remote registries in native mod graph (its only lockfile mode); registry {registry} (the default registry is {})",
                crate::registry::DEFAULT_REGISTRY
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedGraph {
    pub root: ModuleFile,
    /// Only reachable selected modules; keys are opaque canonical repo names.
    /// The root is separate and has canonical repo name "".
    pub modules: BTreeMap<String, ResolvedModule>,
    pub root_mapping: BTreeMap<String, String>,
    /// BazelModuleInspectorFunction's input (bzlmod/BazelModuleInspectorFunction.java):
    /// every discovered module of the un-pruned graph, in discovery (BFS)
    /// order, with its original and resolved dependency edges. Only `mod`
    /// reads it.
    pub inspection: Vec<InspectedModule>,
}

/// A module of the un-pruned dependency graph (Selection.Result.unprunedDepGraph).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InspectedModule {
    /// The module key: name (`""` for the root) and normalized version
    /// (`""` for the root and non-registry overrides).
    pub key: (String, String),
    /// InterimModule.getName/getVersion/getRepoName.
    pub name: String,
    pub version: String,
    pub repo_name: String,
    /// In the resolved (pruned) graph.
    pub used: bool,
    /// Dependency edges by apparent repository name, in declaration order
    /// (InterimModule.getDeps; nodep edges excluded).
    pub dependencies: Vec<InspectedDependency>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedDependency {
    pub repo_name: String,
    /// The key as declared (InterimModule.getOriginalDeps).
    pub original: (String, String),
    /// The key after overrides and selection.
    pub resolved: (String, String),
    pub reason: ResolutionReason,
}

/// AugmentedModule.ResolutionReason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolutionReason {
    Original,
    MinimalVersionSelection,
    SingleVersionOverride,
    MultipleVersionOverride,
    NonRegistryOverride,
}

impl ResolutionReason {
    /// `Ascii.toLowerCase(reason.toString())`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::MinimalVersionSelection => "minimal_version_selection",
            Self::SingleVersionOverride => "single_version_override",
            Self::MultipleVersionOverride => "multiple_version_override",
            Self::NonRegistryOverride => "non_registry_override",
        }
    }

    /// ResolutionReason.getLabel.
    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "",
            Self::MinimalVersionSelection => "MVS",
            Self::SingleVersionOverride => "SVO",
            Self::MultipleVersionOverride => "MVO",
            Self::NonRegistryOverride => "NRO",
        }
    }
}

/// Bazel's Version ordering of two module versions (the empty version is the
/// highest); unparsable spellings compare as strings.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    match (Version::parse(a), Version::parse(b)) {
        (Ok(a), Ok(b)) => a.cmp(&b),
        _ => a.cmp(b),
    }
}

/// Whether `version` is a valid module version (Version.parse).
pub fn parse_version(version: &str) -> Result<String, String> {
    Version::parse(version).map(|version| version.normalized)
}

impl ResolvedGraph {
    /// The selected non-root modules in breadth-first order from the root
    /// (Selection.java:91, 376-410: the resolved dependency graph iterates
    /// in BFS order, dependencies in declaration order; nodep and ignored
    /// dev edges have no repository mapping and are not followed).
    pub fn modules_in_bfs_order(&self) -> Vec<&ResolvedModule> {
        let mut order = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut queue = VecDeque::new();
        let mut enqueue = |dependencies: &mut dyn Iterator<Item = &crate::bzlmod::Dependency>,
                           mapping: &BTreeMap<String, String>,
                           queue: &mut VecDeque<String>| {
            for dependency in dependencies {
                if let Some(canonical) = dependency
                    .effective_repo_name()
                    .and_then(|alias| mapping.get(alias))
                    .filter(|canonical| !canonical.is_empty())
                    && seen.insert(canonical.clone())
                {
                    queue.push_back(canonical.clone());
                }
            }
        };
        enqueue(
            &mut self.root.effective_dependencies(),
            &self.root_mapping,
            &mut queue,
        );
        while let Some(canonical) = queue.pop_front() {
            let Some(module) = self.modules.get(&canonical) else {
                continue;
            };
            order.push(module);
            enqueue(
                &mut module.module.effective_dependencies(),
                &module.mapping,
                &mut queue,
            );
        }
        order
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedModule {
    pub name: String,
    /// Normalized selected version. Non-registry overrides have the empty version;
    /// their declared version is retained in module.module instead.
    pub version: String,
    pub compatibility_level: i32,
    pub canonical_name: String,
    pub module: ModuleFile,
    /// Direct dependency aliases plus the module's own repo name. Only the
    /// root mapping exposes the main repository under the empty apparent name.
    /// Extension imports are NOT repositories until extensions are evaluated.
    pub mapping: BTreeMap<String, String>,
    pub source: ModuleSource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModuleSource {
    Embedded(crate::builtin_tools::BuiltinId),
    LocalPath(PathBuf),
    Git {
        spec: GitSpec,
        local_patches: LocalPatchPlan,
        tree: GitTree,
    },
    /// An `archive_override`: the tree discovery materialized (its MODULE
    /// file was evaluated from it).
    Archive {
        spec: crate::materializer::ArchiveOverride,
        local_patches: LocalPatchPlan,
        root: PathBuf,
        module_file: Vec<u8>,
    },
    Registry {
        registry: Registry,
        name: String,
        version: String,
        /// Original registry MODULE.bazel bytes, before any local patches.
        module_file: Vec<u8>,
        /// Exact patched bytes evaluated during discovery.
        evaluated_module_file: Vec<u8>,
        /// Immutable inputs shared with later source materialization.
        local_patches: LocalPatchPlan,
    },
}

/// One recording evaluation, shared by optional CLI validation and graph demand.
#[derive(Debug)]
pub(crate) struct RootModuleSnapshot {
    root_path: PathBuf,
    module: RootModulePresence,
}

impl RootModuleSnapshot {
    /// The parsed root MODULE.bazel, when present.
    pub(crate) fn module_file(&self) -> Option<&ModuleFile> {
        match &self.module {
            RootModulePresence::Present(module) => Some(module),
            RootModulePresence::Missing(_) => None,
        }
    }

    /// The root module's name and normalized version, as Bazel's
    /// RepositoryMappingValue for the main repository reports them
    /// (skyframe/RepositoryMappingFunction.java:147-159; an absent MODULE.bazel
    /// is the empty root module, RepositoryMappingValue.java:57-58).
    pub(crate) fn identity(&self) -> Result<(String, String), String> {
        match &self.module {
            RootModulePresence::Present(module) => match &module.module {
                Some(info) => Ok((
                    info.name.clone(),
                    normalize_declared_version(&info.version)?,
                )),
                None => Ok((String::new(), String::new())),
            },
            RootModulePresence::Missing(_) => Ok((String::new(), String::new())),
        }
    }
}

#[derive(Debug)]
enum RootModulePresence {
    Present(Box<ModuleFile>),
    Missing(String),
}

/// Resolve a workspace directory's MODULE.bazel using explicit registries.
pub fn resolve(root: &Path, options: &ResolverOptions) -> Result<ResolvedGraph, String> {
    resolve_with_source_cache(root, options, Path::new("bazel-rs-out/repositories"))
}

/// Resolve using a caller-selected source cache; relative caches are root-relative.
pub fn resolve_with_source_cache(
    root: &Path,
    options: &ResolverOptions,
    cache: &Path,
) -> Result<ResolvedGraph, String> {
    options.validate_registries()?;
    let snapshot = read_root_module(root, options)?;
    resolve_from_root_snapshot(&snapshot, options, cache)
}

/// Record the root only, without discovering dependencies or loading definitions.
/// Only absence of MODULE.bazel itself is optional, not an invalid root directory.
pub(crate) fn read_root_module(
    root: &Path,
    options: &ResolverOptions,
) -> Result<RootModuleSnapshot, String> {
    let root_path = crate::observed_fs::canonicalize(root).map_err(|e| {
        format!(
            "cannot resolve root module directory {}: {e}",
            root.display()
        )
    })?;
    if !crate::observed_fs::is_dir(&root_path) {
        return Err(format!(
            "root module path is not a directory: {}",
            root_path.display()
        ));
    }
    let path = root_path.join("MODULE.bazel");
    let source = match crate::observed_fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) => {
            let diagnostic = format!("cannot read MODULE file {}: {error}", path.display());
            return if error.kind() == std::io::ErrorKind::NotFound {
                Ok(RootModuleSnapshot {
                    root_path,
                    module: RootModulePresence::Missing(diagnostic),
                })
            } else {
                Err(diagnostic)
            };
        }
    };
    let module = bzlmod::evaluate_source_with_includes(
        &path.to_string_lossy(),
        source,
        EvaluationContext {
            role: ModuleRole::Root,
            ignore_dev_dependencies: options.ignore_dev_dependencies,
            isolated_extension_usages: options.isolated_extension_usages,
            print_is_noop: false,
        },
        options.builtin_profile.injection(&Key::Root),
        bzlmod::IncludeScope::Root(root_path.clone()),
    )?;
    reject_unused_isolated_usages(&module, options.ignore_dev_dependencies)?;
    Ok(RootModuleSnapshot {
        root_path,
        module: RootModulePresence::Present(Box::new(module)),
    })
}

/// The start of [`reject_unused_isolated_usages`]' BAD_MODULE failure (no
/// event; RepositorySet::validate_root_module adds Bazel's main-repository-mapping
/// wrapper).
pub(crate) const UNUSED_ISOLATED_USAGE: &str = "the isolated usage at ";

/// ModuleFileFunction.buildRootModuleFileValue (bazel/bzlmod/ModuleFileFunction.java:573-584):
/// an isolated usage of the root module whose (only) proxy imports nothing
/// fails. A dev usage under --ignore_dev_dependency is a no-op proxy that
/// creates no usage (ModuleFileGlobals.java:474-479).
fn reject_unused_isolated_usages(
    module: &bzlmod::ModuleFile,
    ignore_dev_dependencies: bool,
) -> Result<(), String> {
    let own_repo_name = module
        .module
        .as_ref()
        .map(|info| info.effective_repo_name())
        .unwrap_or("");
    for usage in &module.extension_usages {
        let Some(first) = usage.declarations.first() else {
            continue;
        };
        if usage.identity.isolation.is_none()
            || (first.dev_dependency && ignore_dev_dependencies)
            || !usage.imports.is_empty()
        {
            continue;
        }
        return Err(format!(
            "{UNUSED_ISOLATED_USAGE}{} of extension {} defined in {} has no effect as no repositories are imported from it. Either import one or more repositories generated by the extension with use_repo or remove the usage.",
            first.location,
            usage.identity.extension_name,
            crate::extension_metadata::normalize_root_extension_bzl_file(
                &usage.identity.label,
                own_repo_name
            ),
        ));
    }
    Ok(())
}

/// Callers must pair the snapshot with the same immutable evaluation options.
pub(crate) fn resolve_from_root_snapshot(
    snapshot: &RootModuleSnapshot,
    options: &ResolverOptions,
    cache: &Path,
) -> Result<ResolvedGraph, String> {
    options.validate_registries()?;
    if let Some(session) = options.registry_session.session() {
        session.warm_known_files(&options.registries);
    }
    let root = match &snapshot.module {
        RootModulePresence::Present(module) => module.as_ref(),
        RootModulePresence::Missing(diagnostic) => return Err(diagnostic.clone()),
    };
    let source_cache = snapshot.root_path.join(cache);
    let no_overrides = BTreeMap::new();
    // Bazel 9.3 ModuleThreadContext.addOverride ignores all MODULE overrides
    // when --ignore_dev_dependency is set, not just development dependencies.
    let overrides = if options.ignore_dev_dependencies {
        &no_overrides
    } else {
        &root.overrides
    };
    let use_embedded_builtin = options.builtin_profile == BuiltinProfile::Bazel93Builtins
        && !overrides.contains_key("bazel_tools");
    if use_embedded_builtin
        && root
            .module
            .as_ref()
            .is_some_and(|info| info.name == "bazel_tools")
    {
        return Err("overriding the root module \"bazel_tools\" is unsupported".to_owned());
    }
    for (name, value) in overrides {
        if root
            .module
            .as_ref()
            .is_some_and(|info| !info.name.is_empty() && info.name == *name)
        {
            return Err(format!(
                "overriding the root module {name:?} is unsupported"
            ));
        }
        if let ModuleOverride::SingleVersion { version, .. } = value {
            // Match Bazel 9.3 ModuleFileFunction: this check looks up the root's
            // apparent dependency name, not the dependency's module name.
            if let Some(dep) = root
                .effective_dependencies()
                .find(|d| d.effective_repo_name() == Some(name.as_str()))
            {
                let requested = Version::parse(&dep.version)?;
                if !requested.normalized.is_empty() && Version::parse(version)? < requested {
                    return Err(format!(
                        "module {name:?} is overridden to version {version:?}, lower than {:?} requested by the root module",
                        dep.version
                    ));
                }
            }
        }
    }
    let discovery = Discovery {
        root_path: snapshot.root_path.clone(),
        source_cache: &source_cache,
        options,
        root,
        overrides,
        use_embedded_builtin,
        prefetched: Default::default(),
    };
    let nodes = discovery.collect()?;
    for name in overrides.keys() {
        if !nodes
            .keys()
            .any(|key| matches!(key, Key::Module { name: found, .. } if found == name))
        {
            return Err(format!(
                "root module specifies an override on nonexistent module {name:?}"
            ));
        }
    }
    let selected = select_versions(&nodes, overrides)?;
    verify_root_direct_deps(&nodes, &selected, options.check_direct_dependencies)?;
    // Selection.java:322-335: nodep-only nodes can invalidate selection, even
    // though those nodes must not appear in the final repository graph.
    selected_reachable(&nodes, &selected, false)?;
    let reachable = selected_reachable(&nodes, &selected, true)?;
    let canonical_names = canonical_names(&reachable, options.builtin_profile)?;
    let mut modules = BTreeMap::new();
    for key in &reachable {
        let Key::Module { name, version } = key else {
            continue;
        };
        let node = &nodes[key];
        let level = node.compatibility_level();
        let source = node.source.clone().expect("discovered non-root source");
        let canonical_name = canonical_names[key].clone();
        modules.insert(
            canonical_name.clone(),
            ResolvedModule {
                name: name.clone(),
                version: version.normalized.clone(),
                compatibility_level: level,
                canonical_name,
                module: node.module.clone(),
                source,
                mapping: mapping(
                    key,
                    &nodes,
                    &selected,
                    &canonical_names,
                    options.builtin_profile,
                )?,
            },
        );
    }
    let root_mapping = mapping(
        &Key::Root,
        &nodes,
        &selected,
        &canonical_names,
        options.builtin_profile,
    )?;
    let inspection = inspection(root, &nodes, &selected, &reachable, overrides)?;
    let graph = ResolvedGraph {
        root: root.clone(),
        modules,
        root_mapping,
        inspection,
    };
    check_selected_registry_modules(&graph, options)?;
    Ok(graph)
}

/// The registry work of BazelModuleResolutionFunction after selection, in
/// resolved-graph (BFS) order: yanked versions (collectYankedVersionsValues
/// and checkNoYankedVersions, :207-242 and :340-375) and, when a lockfile is
/// in use, the repo specs of every selected remote registry module
/// (source.json and bazel_registry.json, :113-131), whose hashes the lockfile
/// records. Records the resolution in the registry session.
fn check_selected_registry_modules(
    graph: &ResolvedGraph,
    options: &ResolverOptions,
) -> Result<(), String> {
    use crate::registry_session::{Fetch, YankedLookup};
    let access = &options.registry_session;
    let selected: Vec<(&Registry, &str, &str)> = graph
        .modules_in_bfs_order()
        .into_iter()
        .filter_map(|module| match &module.source {
            ModuleSource::Registry {
                registry,
                name,
                version,
                ..
            } => Some((registry, name.as_str(), version.as_str())),
            _ => None,
        })
        .collect();
    let module_key = |name: &str, version: &str| {
        format!("{name}@{}", if version.is_empty() { "_" } else { version })
    };
    let mut known = Vec::new();
    let mut fetch = Vec::new();
    for &(registry, name, version) in &selected {
        let key = module_key(name, version);
        let source_url = registry
            .download_location(&format!("modules/{name}/{version}/source.json"))
            .unwrap_or_default();
        let lookup = match access.session() {
            Some(session) => session.yanked_lookup(registry, &key, &source_url),
            None => YankedLookup::Fetch,
        };
        match lookup {
            YankedLookup::Known(info) => known.push((key, info)),
            YankedLookup::Fetch => fetch.push((registry, name, version, key)),
        }
    }
    access.prefetch(
        fetch
            .iter()
            .map(|(registry, name, ..)| {
                ((*registry).clone(), format!("modules/{name}/metadata.json"))
            })
            .collect(),
    );
    let mut values = known;
    for (registry, name, version, key) in fetch {
        values.push((key, selected_yanked_info(access, registry, name, version)?));
    }
    let mut selected_yanked = Vec::new();
    for (key, info) in values {
        let Some(info) = info else {
            continue;
        };
        let allowed = access
            .session()
            .is_some_and(|session| session.yanked_allowed(&key));
        if !allowed {
            return Err(format!(
                "Yanked version detected in your resolved dependency graph: {key}, for the reason: {info}.\nYanked versions may contain serious vulnerabilities and should not be used. To fix this, use a bazel_dep on a newer version of this module. To continue using this version, allow it using the --allow_yanked_versions flag or the BZLMOD_ALLOW_YANKED_VERSIONS env variable."
            ));
        }
        selected_yanked.push((key, info));
    }
    // Bazel computes these repo specs in every lockfile mode; the native
    // profile does so for remote registries when a lockfile is in use
    // (lockfile-off keeps the lazy per-repository source.json reads).
    if access.mode() != crate::lockfile::LockfileMode::Off {
        let remote: Vec<_> = selected
            .iter()
            .filter(|(registry, ..)| registry.local_path().is_none())
            .collect();
        access.prefetch(
            remote
                .iter()
                .map(|(registry, name, version)| {
                    (
                        (*registry).clone(),
                        format!("modules/{name}/{version}/source.json"),
                    )
                })
                .collect(),
        );
        for (registry, name, version) in remote {
            let key = module_key(name, version);
            let wrap = |error: String| {
                format!("Unable to get module repo spec for {key} from registry: {error}")
            };
            let relative = format!("modules/{name}/{version}/source.json");
            let Fetch::Found(bytes) = access.read(registry, &relative).map_err(wrap)? else {
                return Err(wrap(format!(
                    "Module {key}'s source.json not found in registry {}",
                    access.registry_display(registry)
                )));
            };
            let url = registry.location(&relative);
            let source: serde_json::Value = std::str::from_utf8(&bytes)
                .map_err(|error| error.to_string())
                .and_then(|text| serde_json::from_str(text).map_err(|error| error.to_string()))
                .map_err(|error| wrap(format!("Unable to parse json at url {url}: {error}")))?;
            // IndexRegistry.getRepoSpec (:345-391): archive (the default) and
            // local_path sources read bazel_registry.json; git_repository does not.
            let kind = source
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("archive");
            match kind {
                "archive" | "local_path" => {
                    access.read(registry, "bazel_registry.json").map_err(wrap)?;
                }
                "git_repository" => {}
                other => {
                    return Err(wrap(format!(
                        "Invalid source type \"{other}\" for module {key}"
                    )));
                }
            }
        }
    }
    // BazelDepGraphFunction (Bazel 9.3) follows module resolution in every
    // command and lockfile mode: its extension usage table
    // (getExtensionUsagesById, :97-137) fails the command, which reports
    // "Error computing the main repository mapping: <message>"
    // (RepositoryMappingFunction). Only this table is eager; the native
    // preparation catalog (repository_catalog::build: canonical namespaces,
    // imports, budgets) stays demanded lazily, like Bazel's extension and
    // repository evaluation.
    let table = crate::repository_catalog::usage_table(graph, options.ignore_dev_dependencies)
        .map_err(|error| format!("Error computing the main repository mapping: {error}"))?;
    if let Some(session) = access.session() {
        // The usage table prunes preserved extension sections before writing.
        let usages = session
            .mode()
            .writes()
            .then_some(crate::registry_session::ExtensionUsages {
                ids: table.ids,
                isolated_prefixes: table.isolated_prefixes,
            });
        session.record_resolution(crate::registry_session::Resolution {
            selected_yanked,
            usages,
        });
    }
    Ok(())
}

/// The MODULE file name of a module with a non-registry override, as its
/// locations render: `@@<canonical name without version>//:MODULE.bazel`
/// (ModuleFileFunction.getModuleFile, Bazel 9.3 :752-777; well-known names
/// keep their fixed canonical name, ModuleKey.java:45-55).
fn non_registry_module_file(name: &str) -> String {
    let canonical = if matches!(name, "platforms" | "bazel_tools") {
        name.to_owned()
    } else {
        format!("{name}+")
    };
    format!("@@{canonical}//:MODULE.bazel")
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Root,
    Module { name: String, version: Version },
}

#[derive(Debug)]
struct Node {
    module: ModuleFile,
    source: Option<ModuleSource>,
    /// Apparent repository name -> originally requested (override-adjusted) key.
    dependencies: BTreeMap<String, Key>,
    /// Same edges in effective declaration order, for discovery and selection BFS.
    ordered_dependencies: Vec<(String, Key)>,
    /// Fulfilled nodep requests influence selection but never create mappings.
    nodep_dependencies: Vec<Key>,
}
impl Node {
    fn compatibility_level(&self) -> i32 {
        // ModuleFileGlobals.module() stores zero in Bazel 9.3, regardless of
        // the declared value retained by our recording evaluator.
        0
    }
}

struct Discovery<'a> {
    root_path: PathBuf,
    source_cache: &'a Path,
    options: &'a ResolverOptions,
    root: &'a ModuleFile,
    overrides: &'a BTreeMap<String, ModuleOverride>,
    /// Internal default override, deliberately not representable in MODULE syntax.
    use_embedded_builtin: bool,
    /// Keys whose MODULE.bazel was already handed to the parallel prefetch.
    prefetched: std::cell::RefCell<BTreeSet<Key>>,
}
impl Discovery<'_> {
    fn collect(&self) -> Result<BTreeMap<Key, Node>, String> {
        // Discovery.java:62-77. Freeze the name gate for an entire BFS round;
        // newly discovered names can fulfill nodep edges only in a later round.
        // Cache evaluated files, analogous to Bazel's ModuleFileValue cache.
        let mut loaded = BTreeMap::new();
        let mut previous_names = BTreeSet::from([self
            .root
            .module
            .as_ref()
            .map_or("", |info| info.name.as_str())
            .to_owned()]);
        loop {
            let (mut nodes, unfulfilled_names) =
                self.collect_round(&previous_names, &mut loaded)?;
            let names: BTreeSet<_> = nodes
                .values()
                .filter_map(|node| node.module.module.as_ref())
                .map(|info| info.name.clone())
                .collect();
            // Discovery.java:146-163: unfulfilled nodeps disappear from the
            // semantic graph, even though original declarations remain metadata.
            let keys: BTreeSet<_> = nodes.keys().cloned().collect();
            for node in nodes.values_mut() {
                node.nodep_dependencies.retain(|key| keys.contains(key));
            }
            if unfulfilled_names.is_disjoint(&names) {
                return Ok(nodes);
            }
            previous_names = names;
        }
    }

    fn collect_round(
        &self,
        previous_names: &BTreeSet<String>,
        loaded: &mut BTreeMap<Key, (ModuleFile, Option<ModuleSource>)>,
    ) -> Result<(BTreeMap<Key, Node>, BTreeSet<String>), String> {
        let mut nodes = BTreeMap::new();
        let mut unfulfilled_names = BTreeSet::new();
        let mut enqueued = BTreeSet::from([Key::Root]);
        let mut queue = VecDeque::from([Key::Root]);
        while let Some(key) = queue.pop_front() {
            if !loaded.contains_key(&key) {
                // Discovery.java:113-137 fetches a whole horizon at once: in
                // FIFO order, the first key not yet handed to the prefetch
                // starts the next horizon, which is then the entire queue.
                if !self.prefetched.borrow().contains(&key) {
                    self.prefetch(std::iter::once(&key).chain(queue.iter()), loaded);
                }
                let entry = match &key {
                    Key::Root => (self.root.clone(), None),
                    Key::Module { name, version } => {
                        let (module, source) = self.load(name, version)?;
                        (module, Some(source))
                    }
                };
                loaded.insert(key.clone(), entry);
            }
            let (module, source) = loaded[&key].clone();
            let mut dependencies = BTreeMap::new();
            let mut ordered_dependencies = Vec::new();
            let mut nodep_dependencies = Vec::new();
            for dep in module.effective_dependencies() {
                if dep.dev_dependency && (key != Key::Root || self.options.ignore_dev_dependencies)
                {
                    continue;
                }
                let target = self.dependency_key(dep)?;
                if let Some(alias) = dep.effective_repo_name() {
                    ordered_dependencies.push((alias.to_owned(), target.clone()));
                    dependencies.insert(alias.to_owned(), target);
                } else {
                    nodep_dependencies.push(target);
                }
            }
            // Ordinary deps always introduce requested versions. A nodep may
            // introduce a version only when its name existed in the prior round.
            for (target, is_nodep) in ordered_dependencies
                .iter()
                .map(|(_, key)| (key, false))
                .chain(nodep_dependencies.iter().map(|key| (key, true)))
            {
                if is_nodep
                    && !enqueued.contains(target)
                    && let Key::Module { name, .. } = target
                    && !previous_names.contains(name)
                {
                    unfulfilled_names.insert(name.clone());
                    continue;
                }
                if enqueued.insert(target.clone()) {
                    if enqueued.len() > MAX_DISCOVERED_MODULES {
                        return Err(format!(
                            "module discovery exceeded {MAX_DISCOVERED_MODULES} unique requested versions"
                        ));
                    }
                    queue.push_back(target.clone());
                }
            }
            nodes.insert(
                key,
                Node {
                    module,
                    source,
                    dependencies,
                    ordered_dependencies,
                    nodep_dependencies,
                },
            );
        }
        Ok((nodes, unfulfilled_names))
    }

    /// Warm the registry memo with the first-registry MODULE.bazel of every
    /// pending key that `load` would read from a registry.
    fn prefetch<'k>(
        &self,
        keys: impl Iterator<Item = &'k Key>,
        loaded: &BTreeMap<Key, (ModuleFile, Option<ModuleSource>)>,
    ) {
        if self.options.registry_session.session().is_none() {
            return;
        }
        let mut prefetched = self.prefetched.borrow_mut();
        let mut items = Vec::new();
        for key in keys {
            let Key::Module { name, version } = key else {
                continue;
            };
            if loaded.contains_key(key) || !prefetched.insert(key.clone()) {
                continue;
            }
            if version.normalized.is_empty()
                || (name == "bazel_tools"
                    && (self.use_embedded_builtin
                        || self.options.builtin_profile == BuiltinProfile::ExplicitModules))
            {
                continue;
            }
            let registries = match self.overrides.get(name) {
                Some(
                    ModuleOverride::Git { .. }
                    | ModuleOverride::Archive { .. }
                    | ModuleOverride::LocalPath { .. },
                ) => continue,
                Some(
                    ModuleOverride::SingleVersion { registry, .. }
                    | ModuleOverride::MultipleVersion { registry, .. },
                ) if !registry.is_empty() => match Registry::parse(registry) {
                    Ok(registry) => vec![registry],
                    Err(_) => continue,
                },
                _ => self.options.registries.clone(),
            };
            // Stop before the first registry `load` would reject.
            let registries: Vec<_> = registries
                .into_iter()
                .take_while(|registry| self.options.validate_registry(registry).is_ok())
                .collect();
            if registries.is_empty() {
                continue;
            }
            items.push((
                registries,
                format!("modules/{name}/{}/MODULE.bazel", version.normalized),
            ));
        }
        drop(prefetched);
        self.options.registry_session.prefetch_fallbacks(items);
    }

    fn dependency_key(&self, dep: &Dependency) -> Result<Key, String> {
        // Dependencies back to the root never require a registry version of it.
        if self
            .root
            .module
            .as_ref()
            .is_some_and(|info| !info.name.is_empty() && info.name == dep.name)
        {
            return Ok(Key::Root);
        }
        let version = if self.use_embedded_builtin && dep.name == "bazel_tools" {
            Version::default()
        } else {
            match self.overrides.get(&dep.name) {
                Some(
                    ModuleOverride::LocalPath { .. }
                    | ModuleOverride::Git { .. }
                    | ModuleOverride::Archive { .. },
                ) => Version::default(),
                Some(ModuleOverride::SingleVersion { version, .. }) => {
                    Version::parse(if version.is_empty() {
                        &dep.version
                    } else {
                        version
                    })?
                }
                Some(ModuleOverride::MultipleVersion { .. }) | None => {
                    Version::parse(&dep.version)?
                }
            }
        };
        Ok(Key::Module {
            name: dep.name.clone(),
            version,
        })
    }

    fn load(&self, name: &str, version: &Version) -> Result<(ModuleFile, ModuleSource), String> {
        if name == "bazel_tools" && self.options.builtin_profile == BuiltinProfile::ExplicitModules
        {
            return Err("built-in bazel_tools is unavailable in the local module resolver; no built-in repository is fabricated".to_owned());
        }
        let injection = self.options.builtin_profile.injection(&Key::Module {
            name: name.to_owned(),
            version: version.clone(),
        });
        if name == "bazel_tools" && self.use_embedded_builtin {
            let path = "@bazel_tools//:MODULE.bazel";
            let source = std::str::from_utf8(crate::builtin_tools::module_bytes())
                .map_err(|error| format!("embedded MODULE file {path} is not UTF-8: {error}"))?;
            let module = bzlmod::evaluate_source_with_builtins(
                path,
                source.to_owned(),
                EvaluationContext {
                    role: ModuleRole::Dependency,
                    ignore_dev_dependencies: self.options.ignore_dev_dependencies,
                    isolated_extension_usages: self.options.isolated_extension_usages,
                    // A built-in module (a NonRegistryOverride) prints.
                    print_is_noop: false,
                },
                injection,
            )?;
            validate_declared_module(&module, name, None, path)?;
            return Ok((
                module,
                ModuleSource::Embedded(crate::builtin_tools::BuiltinId::BazelTools93),
            ));
        }
        match self.overrides.get(name) {
            Some(ModuleOverride::Git {
                remote,
                commit,
                tag,
                branch,
                init_submodules,
                recursive_init_submodules,
                strip_prefix,
                build_file_content,
                patches,
                unsupported,
            }) => {
                if let Some(attribute) = unsupported.first() {
                    return Err(format!(
                        "git_override for module {name:?}: git_repository attribute {attribute:?} is not implemented natively"
                    ));
                }
                // git.bzl _clone_or_update_repo.
                if [commit, tag, branch]
                    .iter()
                    .filter(|v| !v.is_empty())
                    .count()
                    > 1
                {
                    return Err(format!(
                        "error fetching git_override of module {name:?} (@@{name}+): At most one of commit, tag, or branch may be provided"
                    ));
                }
                // Patch inputs before resolving a ref or fetching anything.
                let local_patches = patch_inputs::snapshot(&self.root_path, self.root, patches)?;
                local_patches.validate_override_materialization()?;
                let resolved_from = if !commit.is_empty() {
                    None
                } else if !tag.is_empty() {
                    Some("tag")
                } else if !branch.is_empty() {
                    Some("branch")
                } else {
                    Some("")
                };
                let commit = if !commit.is_empty() {
                    commit.clone()
                } else {
                    let reference = if !tag.is_empty() {
                        git_source::GitRef::Tag(tag)
                    } else if !branch.is_empty() {
                        git_source::GitRef::Branch(branch)
                    } else {
                        git_source::GitRef::Head
                    };
                    // Per-workspace state (crate::worktree), beside the
                    // shared `<cache>/repositories` store.
                    let pins = crate::worktree::state_directory(
                        self.source_cache.parent().unwrap_or(self.source_cache),
                    )
                    .join("pins")
                    .join("git");
                    let identity = serde_json::json!({
                        "strip_prefix": strip_prefix,
                        "init_submodules": [init_submodules, recursive_init_submodules],
                        "build_file_content": build_file_content,
                        "patches": local_patches.cache_identity(),
                    });
                    git_source::resolve_ref(
                        remote,
                        reference,
                        &identity,
                        self.source_cache,
                        &pins,
                        self.options.allow_remote,
                        self.options.registry_session.publication_proof(),
                    )
                    .map_err(|error| {
                        format!(
                            "error fetching git_override of module {name:?} (@@{name}+): {error}"
                        )
                    })?
                };
                let spec = GitSpec {
                    remote: remote.clone(),
                    commit,
                    strip_prefix: strip_prefix.clone(),
                    init_submodules: *init_submodules || *recursive_init_submodules,
                    build_file_content: build_file_content.clone(),
                    resolved_from,
                    canonical: format!("{name}+"),
                };
                spec.validate(self.options.allow_remote)?;
                let (tree, module) = git_source::resolve_current(
                    &spec,
                    &local_patches,
                    self.source_cache,
                    self.options.allow_remote,
                    self.options.registry_session.publication_proof(),
                    |root, bytes| {
                        let path = root.join("MODULE.bazel").display().to_string();
                        let source = String::from_utf8(bytes.to_vec()).map_err(|error| {
                            format!("Git MODULE file {path} is not UTF-8: {error}")
                        })?;
                        let module = bzlmod::evaluate_source_with_includes(
                            &non_registry_module_file(name),
                            source,
                            EvaluationContext {
                                role: ModuleRole::Dependency,
                                ignore_dev_dependencies: self.options.ignore_dev_dependencies,
                                isolated_extension_usages: self.options.isolated_extension_usages,
                                print_is_noop: false,
                            },
                            injection,
                            bzlmod::IncludeScope::Root(root.to_path_buf()),
                        )?;
                        validate_declared_module(&module, name, None, &path)?;
                        Ok(module)
                    },
                )?;
                return Ok((
                    module,
                    ModuleSource::Git {
                        spec,
                        local_patches,
                        tree,
                    },
                ));
            }
            Some(ModuleOverride::Archive {
                urls,
                integrity,
                sha256,
                strip_prefix,
                archive_type,
                build_file_content,
                patches,
                unsupported,
            }) => {
                if let Some(attribute) = unsupported.first() {
                    return Err(format!(
                        "archive_override for module {name:?}: http_archive attribute {attribute:?} is not implemented natively"
                    ));
                }
                let spec = crate::materializer::ArchiveOverride {
                    canonical: format!("{name}+"),
                    urls: urls.clone(),
                    integrity: if integrity.is_empty() && !sha256.is_empty() {
                        crate::materializer::sha256_integrity(sha256)?
                    } else {
                        integrity.clone()
                    },
                    strip_prefix: strip_prefix.clone(),
                    archive_type: archive_type.clone(),
                    build_file_content: build_file_content.clone(),
                };
                let local_patches = patch_inputs::snapshot(&self.root_path, self.root, patches)?;
                let (root, module_file, module) = crate::materializer::materialize_override(
                    &spec,
                    &local_patches,
                    self.source_cache,
                    true,
                    self.options.registry_session.publication_proof(),
                    |root, bytes| {
                        let path = root.join("MODULE.bazel").display().to_string();
                        let source = String::from_utf8(bytes.to_vec())
                            .map_err(|error| format!("MODULE file {path} is not UTF-8: {error}"))?;
                        let module = bzlmod::evaluate_source_with_includes(
                            &non_registry_module_file(name),
                            source,
                            EvaluationContext {
                                role: ModuleRole::Dependency,
                                ignore_dev_dependencies: self.options.ignore_dev_dependencies,
                                isolated_extension_usages: self.options.isolated_extension_usages,
                                print_is_noop: false,
                            },
                            injection,
                            bzlmod::IncludeScope::Root(root.to_path_buf()),
                        )?;
                        validate_declared_module(&module, name, None, &path)?;
                        Ok(module)
                    },
                )
                .map_err(|error| {
                    format!(
                        "error fetching archive_override of module {name:?} (@@{name}+): {error}"
                    )
                })?;
                return Ok((
                    module,
                    ModuleSource::Archive {
                        spec,
                        local_patches,
                        root,
                        module_file,
                    },
                ));
            }
            _ => {}
        }
        if let Some(ModuleOverride::LocalPath { path }) = self.overrides.get(name) {
            // Root-relative, not relative to whichever transitive module uses it.
            let path =
                crate::observed_fs::canonicalize(self.root_path.join(path)).map_err(|e| {
                    format!("cannot resolve local override for {name:?} at {path:?}: {e}")
                })?;
            let file = path.join("MODULE.bazel");
            if self.options.registry_session.publication_proof() {
                let cache = crate::observed_fs::canonicalize(self.source_cache)
                    .unwrap_or_else(|_| self.source_cache.to_path_buf());
                if path.starts_with(&cache)
                    || !crate::repository_warm::proof_path(&path, "MODULE.bazel", Some(&cache))
                {
                    return Err("local override MODULE requires an unproved derived root".into());
                }
            }
            let source = crate::observed_fs::read_to_string(&file)
                .map_err(|e| format!("cannot read MODULE file {}: {e}", file.display()))?;
            let module = bzlmod::evaluate_source_with_includes(
                &non_registry_module_file(name),
                source,
                EvaluationContext {
                    role: ModuleRole::Dependency,
                    ignore_dev_dependencies: self.options.ignore_dev_dependencies,
                    isolated_extension_usages: self.options.isolated_extension_usages,
                    print_is_noop: false,
                },
                injection,
                bzlmod::IncludeScope::Root(path.clone()),
            )?;
            validate_declared_module(&module, name, None, &path.display().to_string())?;
            return Ok((module, ModuleSource::LocalPath(path)));
        }
        if version.normalized.is_empty() {
            return Err(format!(
                "dependency {name:?} has no registry version and no local_path_override"
            ));
        }
        let override_registry = match self.overrides.get(name) {
            Some(
                ModuleOverride::SingleVersion { registry, .. }
                | ModuleOverride::MultipleVersion { registry, .. },
            ) if !registry.is_empty() => Some(vec![Registry::parse(registry)?]),
            _ => None,
        };
        let registries = override_registry
            .as_deref()
            .unwrap_or(&self.options.registries);
        for registry in registries {
            self.options.validate_registry(registry)?;
            let relative = format!("modules/{name}/{}/MODULE.bazel", version.normalized);
            let path = registry.location(&relative);
            // ModuleFileFunction.java:820-850: a missing file tries the next
            // registry; a MissingChecksumException is reported as is
            // (:841-843); any other failure is an error accessing this one.
            let fetched = self
                .options
                .registry_session
                .read(registry, &relative)
                .map_err(|error| {
                    if registry.local_path().is_some()
                        || error.starts_with("Missing checksum for registry file ")
                    {
                        error
                    } else {
                        crate::exit_code::note_registry_access_failure();
                        format!(
                            "Error accessing registry {}: {error}",
                            self.options.registry_session.registry_display(registry)
                        )
                    }
                })?;
            let crate::registry_session::Fetch::Found(bytes) = fetched else {
                continue;
            };
            let source = std::str::from_utf8(&bytes)
                .map_err(|_| format!("registry entry is not UTF-8: {path}"))?;
            let module_file = source.as_bytes().to_vec();
            let local_patches = match self.overrides.get(name) {
                Some(ModuleOverride::SingleVersion { patches, .. }) => {
                    patch_inputs::snapshot(&self.root_path, self.root, patches)?
                }
                _ => LocalPatchPlan::default(),
            };
            let evaluated_module_file = local_patches.apply_module(&module_file)?;
            let source = String::from_utf8(evaluated_module_file.clone())
                .map_err(|error| format!("patched MODULE file {path} is not UTF-8: {error}"))?;
            let module = bzlmod::evaluate_source_with_includes(
                &path,
                source,
                EvaluationContext {
                    role: ModuleRole::Dependency,
                    ignore_dev_dependencies: self.options.ignore_dev_dependencies,
                    isolated_extension_usages: self.options.isolated_extension_usages,
                    // ModuleFileFunction.java:244-246: print is a no-op for registry modules.
                    print_is_noop: true,
                },
                injection,
                bzlmod::IncludeScope::Registry,
            )?;
            validate_declared_module(&module, name, Some(version), &path)?;
            return Ok((
                module,
                ModuleSource::Registry {
                    registry: registry.clone(),
                    name: name.to_owned(),
                    version: version.normalized.clone(),
                    module_file,
                    evaluated_module_file,
                    local_patches,
                },
            ));
        }
        Err(format!(
            "module {name}@{} was not found in registries [{}]",
            version.normalized,
            registries
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

fn validate_declared_module(
    module: &ModuleFile,
    name: &str,
    version: Option<&Version>,
    path: &str,
) -> Result<(), String> {
    let info = module
        .module
        .as_ref()
        .ok_or_else(|| format!("dependency module {name:?} at {path} must declare module()"))?;
    if info.name != name {
        return Err(format!(
            "module name mismatch at {path}: requested {name:?}, declared {:?}",
            info.name
        ));
    }
    if let Some(version) = version {
        let declared = Version::parse(&info.version)?;
        if declared != *version {
            return Err(format!(
                "module version mismatch at {path}: requested {:?}, declared {:?}",
                version.normalized, info.version
            ));
        }
    }
    Ok(())
}

struct Selection {
    /// Resolution for every discovered key, including unselected versions.
    replacements: BTreeMap<Key, Key>,
    /// Above-ceiling groups are errors only if reached in the validation walk.
    forbidden: BTreeSet<Key>,
}
fn select_versions(
    nodes: &BTreeMap<Key, Node>,
    overrides: &BTreeMap<String, ModuleOverride>,
) -> Result<Selection, String> {
    let mut allowed = BTreeMap::new();
    for (name, value) in overrides {
        if let ModuleOverride::MultipleVersion { versions, .. } = value {
            if versions.len() < 2 {
                return Err(format!(
                    "multiple_version_override for {name:?} requires at least 2 versions"
                ));
            }
            let mut versions_set = BTreeSet::new();
            for text in versions {
                let version = Version::parse(text)?;
                if !nodes.contains_key(&Key::Module {
                    name: name.clone(),
                    version: version.clone(),
                }) {
                    return Err(format!(
                        "multiple_version_override for {name:?} contains version {:?}, but it does not exist in the discovered dependency graph",
                        version.normalized
                    ));
                }
                versions_set.insert(version);
            }
            allowed.insert(name.clone(), versions_set);
        }
    }
    // All compatibility levels and maximum compatibility levels are no-ops in
    // Bazel 9.3, so every DepSpec has exactly one possible resolution. This is
    // Selection.java's group selection without its obsolete CL cartesian product.
    let mut highest = BTreeMap::new();
    for key in nodes.keys() {
        let Key::Module { name, version } = key else {
            continue;
        };
        let replace = match highest.get(name) {
            Some(Key::Module { version: old, .. }) => version > old,
            _ => true,
        };
        if replace {
            highest.insert(name.clone(), key.clone());
        }
    }
    let mut replacements = BTreeMap::from([(Key::Root, Key::Root)]);
    let mut forbidden = BTreeSet::new();
    for key in nodes.keys() {
        let Key::Module { name, version } = key else {
            continue;
        };
        let replacement = if let Some(versions) = allowed.get(name) {
            if let Some(ceiling) = versions.range(version.clone()..).next() {
                // The ceiling itself is discovered, so it is the highest
                // version in this allowed-version selection group.
                Key::Module {
                    name: name.clone(),
                    version: ceiling.clone(),
                }
            } else {
                // Selection.java:174-179,285-290: all above-ceiling versions
                // share the EMPTY sentinel group, selecting its maximum.
                forbidden.insert(key.clone());
                highest[name].clone()
            }
        } else {
            highest[name].clone()
        };
        replacements.insert(key.clone(), replacement);
    }
    Ok(Selection {
        replacements,
        forbidden,
    })
}

/// BazelModuleInspectorFunction.computeAugmentedGraph's inputs: the
/// un-pruned graph in Discovery's BFS order (Discovery.java:113-137), each
/// edge with its declared key, its resolved key and the reason.
fn inspection(
    root: &ModuleFile,
    nodes: &BTreeMap<Key, Node>,
    selected: &Selection,
    reachable: &BTreeSet<Key>,
    overrides: &BTreeMap<String, ModuleOverride>,
) -> Result<Vec<InspectedModule>, String> {
    let key_pair = |key: &Key| match key {
        Key::Root => (String::new(), String::new()),
        Key::Module { name, version } => (name.clone(), version.normalized.clone()),
    };
    let root_name = root.module.as_ref().map_or("", |info| info.name.as_str());
    let mut order = Vec::new();
    let mut seen = BTreeSet::from([Key::Root]);
    let mut queue = VecDeque::from([Key::Root]);
    while let Some(key) = queue.pop_front() {
        let Some(node) = nodes.get(&key) else {
            continue;
        };
        order.push(key.clone());
        for target in node
            .ordered_dependencies
            .iter()
            .map(|(_, target)| target)
            .chain(&node.nodep_dependencies)
        {
            if seen.insert(target.clone()) {
                queue.push_back(target.clone());
            }
        }
    }
    order.extend(nodes.keys().filter(|key| !seen.contains(*key)).cloned());
    let mut modules = Vec::new();
    for key in order {
        let node = &nodes[&key];
        let (name, version, repo_name) = match &node.module.module {
            Some(info) => (
                info.name.clone(),
                Version::parse(&info.version)
                    .map(|version| version.normalized)
                    .unwrap_or_else(|_| info.version.clone()),
                info.effective_repo_name().to_owned(),
            ),
            None => (String::new(), String::new(), String::new()),
        };
        let mut dependencies = Vec::new();
        for (alias, target) in &node.ordered_dependencies {
            // Apparent names are unique among a module's bazel_deps.
            let declared = node
                .module
                .effective_dependencies()
                .find(|dep| dep.effective_repo_name() == Some(alias));
            let original = match declared {
                Some(dep) if !root_name.is_empty() && dep.name == root_name => {
                    (String::new(), String::new())
                }
                Some(dep) => (
                    dep.name.clone(),
                    Version::parse(&dep.version)
                        .map(|version| version.normalized)
                        .unwrap_or_default(),
                ),
                None => key_pair(target),
            };
            let resolved = key_pair(selected_key(target, selected)?);
            let reason = if resolved.1 == original.1 {
                ResolutionReason::Original
            } else {
                match overrides.get(&resolved.0) {
                    Some(ModuleOverride::SingleVersion { .. }) => {
                        ResolutionReason::SingleVersionOverride
                    }
                    Some(ModuleOverride::MultipleVersion { .. }) => {
                        ResolutionReason::MultipleVersionOverride
                    }
                    Some(_) => ResolutionReason::NonRegistryOverride,
                    None => ResolutionReason::MinimalVersionSelection,
                }
            };
            dependencies.push(InspectedDependency {
                repo_name: alias.clone(),
                original,
                resolved,
                reason,
            });
        }
        modules.push(InspectedModule {
            used: reachable.contains(&key),
            key: key_pair(&key),
            name,
            version,
            repo_name,
            dependencies,
        });
    }
    Ok(modules)
}

/// BazelModuleResolutionFunction.verifyRootModuleDirectDepsAreAccurate
/// (:261-292): every direct dependency of the root, as requested after the
/// overrides (Discovery.applyOverrides), against its selected version, in
/// declaration order. A mismatch is a WARNING event, or under `error` an
/// ERROR event each and then the resolution failure.
fn verify_root_direct_deps(
    nodes: &BTreeMap<Key, Node>,
    selected: &Selection,
    mode: CheckDirectDeps,
) -> Result<(), String> {
    if mode == CheckDirectDeps::Off {
        return Ok(());
    }
    // ModuleKey.toString (:63-68).
    let display = |key: &Key| match key {
        Key::Root => "<root>".to_owned(),
        Key::Module { name, version } if version.normalized.is_empty() => format!("{name}@_"),
        Key::Module { name, version } => format!("{name}@{}", version.normalized),
    };
    let mut failure = false;
    for (repo, requested) in &nodes[&Key::Root].ordered_dependencies {
        let resolved = selected_key(requested, selected)?;
        if resolved == requested {
            continue;
        }
        let message = format!(
            "For repository '{repo}', the root module requires module version {}, but got {} in the resolved dependency graph. Please update the version in your MODULE.bazel or set --check_direct_dependencies=off",
            display(requested),
            display(resolved)
        );
        if mode == CheckDirectDeps::Warning {
            crate::note!("WARNING: {message}");
        } else {
            // In the console's order (module resolution may run inside
            // analysis, crate::ui::raw).
            crate::ui::raw(
                format!("{}\n", crate::ui::event_line(&format!("ERROR: {message}"))).as_bytes(),
            );
            failure = true;
        }
    }
    if failure {
        return Err(DIRECT_DEPS_CHECK_FAILED.to_owned());
    }
    Ok(())
}

/// The resolution failure of `--check_direct_dependencies=error`
/// (BazelModuleResolutionFunction, :285-289).
pub const DIRECT_DEPS_CHECK_FAILED: &str = "Direct dependency check failed.";

fn selected_key<'a>(key: &Key, selected: &'a Selection) -> Result<&'a Key, String> {
    selected
        .replacements
        .get(key)
        .ok_or_else(|| format!("internal error: missing selection for {key:?}"))
}

fn selected_reachable(
    nodes: &BTreeMap<Key, Node>,
    selected: &Selection,
    ignore_nodeps: bool,
) -> Result<BTreeSet<Key>, String> {
    let mut reachable = BTreeSet::new();
    let mut queue = VecDeque::from([Key::Root]);
    while let Some(key) = queue.pop_front() {
        if !reachable.insert(key.clone()) {
            continue;
        }
        if selected.forbidden.contains(&key) {
            return Err(format!(
                "reachable module {key:?} is not allowed by the multiple_version_override (above the allowed version ceiling)"
            ));
        }
        let node = &nodes[&key];
        // Selection.java:454-471 checks ordinary dependencies, even on nodes
        // reachable only through nodep edges. Nodeps themselves have no aliases.
        let mut dependency_targets = BTreeMap::new();
        for (alias, target) in &node.ordered_dependencies {
            let target = selected_key(target, selected)?;
            if let Some(previous) = dependency_targets.insert(target, alias) {
                return Err(format!(
                    "duplicate resolved dependency {target:?} under apparent repository names {previous:?} and {alias:?}"
                ));
            }
            queue.push_back(target.clone());
        }
        if !ignore_nodeps {
            for target in &node.nodep_dependencies {
                queue.push_back(selected_key(target, selected)?.clone());
            }
        }
    }
    Ok(reachable)
}

fn canonical_names(
    reachable: &BTreeSet<Key>,
    profile: BuiltinProfile,
) -> Result<BTreeMap<Key, String>, String> {
    let mut counts = BTreeMap::new();
    for key in reachable {
        if let Key::Module { name, .. } = key {
            *counts.entry(name.clone()).or_insert(0usize) += 1;
        }
    }
    let mut names = BTreeMap::new();
    let mut unique = BTreeSet::new();
    for key in reachable {
        let canonical = match key {
            Key::Root => String::new(),
            // ModuleKey.java:45-55,97-127: well-known repos keep fixed names.
            Key::Module { name, .. }
                if name == "platforms"
                    || (name == "bazel_tools" && profile == BuiltinProfile::Bazel93Builtins) =>
            {
                name.clone()
            }
            Key::Module { name, version } if counts[name] > 1 => {
                format!("{name}+{}", version.normalized)
            }
            Key::Module { name, .. } => format!("{name}+"),
        };
        if !unique.insert(canonical.clone()) {
            return Err(format!(
                "canonical repository name collision {canonical:?}: multiple versions of a well-known repository cannot coexist"
            ));
        }
        names.insert(key.clone(), canonical);
    }
    Ok(names)
}

fn mapping(
    key: &Key,
    nodes: &BTreeMap<Key, Node>,
    selected: &Selection,
    canonical_names: &BTreeMap<Key, String>,
    profile: BuiltinProfile,
) -> Result<BTreeMap<String, String>, String> {
    let canonical = canonical_names[key].clone();
    let node = &nodes[key];
    let mut mapping = BTreeMap::new();
    // Module.java:49-67: only the root can see the main repository as `@`.
    // External modules refer to themselves by their declared repository name.
    if *key == Key::Root {
        mapping.insert(String::new(), String::new());
    }
    if let Some(info) = &node.module.module
        && !info.effective_repo_name().is_empty()
    {
        mapping.insert(info.effective_repo_name().to_owned(), canonical);
    }
    for (alias, target) in &node.dependencies {
        let target = canonical_names[selected_key(target, selected)?].clone();
        if mapping.insert(alias.clone(), target).is_some() {
            return Err(format!(
                "repository alias {alias:?} conflicts with the module's own repository name"
            ));
        }
    }
    // Every module sees `@bazel_tools` (ModuleThreadContext.buildModule,
    // Bazel 9.3 bzlmod/ModuleThreadContext.java:383-401, adds the built-in
    // dependency to every module but bazel_tools itself; Module
    // .getRepoMappingWithBazelDepsOnly, Module.java:49-67, maps it to the
    // well-known canonical name, ModuleKey.java:45-55). The explicit-module
    // profile does not discover the built-in MODULE or materialize its
    // contents: the entry only names the repository, and demanding it fails
    // explicitly (docs/BUILTIN_MODULES.md). A module that itself declares the
    // name keeps its declaration (legacy recording, not Bazel's rejection).
    if profile == BuiltinProfile::ExplicitModules
        && !matches!(key, Key::Module { name, .. } if name == "bazel_tools")
    {
        mapping
            .entry("bazel_tools".to_owned())
            .or_insert_with(|| "bazel_tools".to_owned());
    }
    Ok(mapping)
}

/// The yanked info of the selected `version` from metadata.json
/// (IndexRegistry.getYankedVersions, :581-610).
fn selected_yanked_info(
    access: &crate::registry_session::SessionHandle,
    registry: &Registry,
    name: &str,
    version: &str,
) -> Result<Option<String>, String> {
    let relative = format!("modules/{name}/metadata.json");
    let path = registry.location(&relative);
    let crate::registry_session::Fetch::Found(bytes) = access.read(registry, &relative)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| format!("registry entry is not UTF-8: {path}"))?;
    // IndexRegistry.grabJson treats blank documents as absent metadata.
    if text.trim().is_empty() {
        return Ok(None);
    }
    let metadata: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("invalid registry metadata {path}: {e}"))?;
    let object = metadata
        .as_object()
        .ok_or_else(|| format!("registry metadata must be an object: {path}"))?;
    let Some(yanked) = object.get("yanked_versions") else {
        return Ok(None);
    };
    // IndexRegistry.getYankedVersions treats a null field as an empty map.
    if yanked.is_null() {
        return Ok(None);
    }
    let yanked = yanked
        .as_object()
        .ok_or_else(|| format!("yanked_versions must be an object: {path}"))?;
    let selected = Version::parse(version)?;
    for (v, reason) in yanked {
        let reason = reason
            .as_str()
            .ok_or_else(|| format!("yanked version reason must be a string: {path}"))?;
        if Version::parse(v)? == selected {
            return Ok(Some(reason.to_owned()));
        }
    }
    Ok(None)
}

/// Normalize declared module versions for extension module views without
/// replacing them with the resolver's empty non-registry override version.
pub(crate) fn normalize_declared_version(declared: &str) -> Result<String, String> {
    Version::parse(declared).map(|version| version.normalized)
}

/// Bazel Version/Identifier ordering, not SemVer's numeric-only release rules:
/// release identifiers may contain letters and the release length is unbounded.
/// Build metadata is ignored; numeric identifier ties compare original spelling.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Version {
    normalized: String,
    release: Vec<Identifier>,
    prerelease: Vec<Identifier>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Identifier {
    spelling: String,
    number: Option<u64>,
}
impl Identifier {
    fn parse(s: &str) -> Result<Self, String> {
        if s.is_empty() {
            return Err("empty version identifier".to_owned());
        }
        let number = if s.bytes().all(|b| b.is_ascii_digit()) {
            Some(
                s.parse::<u64>()
                    .map_err(|_| format!("numeric version identifier is too large: {s}"))?,
            )
        } else {
            None
        };
        Ok(Self {
            spelling: s.to_owned(),
            number,
        })
    }
}
impl Ord for Identifier {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.number, other.number) {
            (Some(a), Some(b)) => a.cmp(&b).then_with(|| self.spelling.cmp(&other.spelling)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => self.spelling.cmp(&other.spelling),
        }
    }
}
impl PartialOrd for Identifier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Version {
    fn parse(s: &str) -> Result<Self, String> {
        if s.is_empty() {
            return Ok(Self::default());
        }
        let (main, build) = s.split_once('+').map_or((s, None), |(a, b)| (a, Some(b)));
        let (release, prerelease) = main
            .split_once('-')
            .map_or((main, None), |(a, b)| (a, Some(b)));
        let valid = |part: &str, hyphens: bool| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || (hyphens && b == b'-'))
        };
        if !valid(release, false)
            || prerelease.is_some_and(|p| !valid(p, true))
            || build.is_some_and(|p| !valid(p, true))
        {
            return Err(format!("invalid module version {s:?}"));
        }
        let identifiers = |part: &str| {
            part.split('.')
                .map(Identifier::parse)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("invalid module version {s:?}: {e}"))
        };
        Ok(Self {
            normalized: main.to_owned(),
            release: identifiers(release)?,
            prerelease: prerelease.map(identifiers).transpose()?.unwrap_or_default(),
        })
    }
}
impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.normalized
            .is_empty()
            .cmp(&other.normalized.is_empty())
            .then_with(|| self.release.cmp(&other.release))
            .then_with(|| self.prerelease.is_empty().cmp(&other.prerelease.is_empty()))
            .then_with(|| self.prerelease.cmp(&other.prerelease))
    }
}
impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);
    struct Fixture {
        base: PathBuf,
        root: PathBuf,
        registry: PathBuf,
    }
    impl Fixture {
        fn new(root_source: &str) -> Self {
            let base = crate::test_temp::root().join(format!(
                "bazel-rs-module-graph-{}-{}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            let root = base.join("root");
            let registry = base.join("registry");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&registry).unwrap();
            std::fs::write(root.join("MODULE.bazel"), root_source).unwrap();
            Self {
                base,
                root,
                registry,
            }
        }
        fn module(&self, name: &str, version: &str, rest: &str) {
            self.raw_module(
                name,
                version,
                &format!("module(name={name:?},version={version:?})\n{rest}"),
            );
        }
        fn raw_module(&self, name: &str, version: &str, source: &str) {
            let path = self.registry.join("modules").join(name).join(version);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("MODULE.bazel"), source).unwrap();
        }
        fn options(&self) -> ResolverOptions {
            ResolverOptions {
                registries: vec![self.registry.clone().into()],
                ..Default::default()
            }
        }
        fn resolve(&self) -> ResolvedGraph {
            resolve(&self.root, &self.options()).unwrap()
        }
        fn fails(&self, expected: &str) {
            let error = resolve(&self.root, &self.options()).unwrap_err();
            assert!(
                error.contains(expected),
                "expected {expected:?}, got {error}"
            );
        }
        fn local(&self, path: &str, source: &str) -> PathBuf {
            let path = self.root.join(path);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("MODULE.bazel"), source).unwrap();
            std::fs::canonicalize(path).unwrap()
        }
        fn metadata(&self, name: &str, text: &str) {
            std::fs::write(
                self.registry
                    .join("modules")
                    .join(name)
                    .join("metadata.json"),
                text,
            )
            .unwrap();
        }
        fn patch(&self, name: &str, text: &str) {
            std::fs::write(self.root.join("BUILD.bazel"), "not evaluated !!!").unwrap();
            std::fs::write(self.root.join(name), text).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn root_module_reader_distinguishes_absence_from_invalid_roots_and_read_errors() {
        let f = Fixture::new("");
        let path = f.root.join("MODULE.bazel");
        std::fs::remove_file(&path).unwrap();
        let expected = bzlmod::evaluate(&path).unwrap_err();
        let snapshot = read_root_module(&f.root, &f.options()).unwrap();
        assert_eq!(snapshot.root_path, std::fs::canonicalize(&f.root).unwrap());
        assert!(
            matches!(&snapshot.module, RootModulePresence::Missing(error) if error == &expected)
        );
        assert_eq!(resolve(&f.root, &f.options()).unwrap_err(), expected);
        assert_eq!(
            resolve_with_source_cache(&f.root, &f.options(), Path::new("custom")).unwrap_err(),
            expected
        );
        std::fs::write(&path, "module(name='new')").unwrap();
        assert_eq!(
            resolve_from_root_snapshot(&snapshot, &f.options(), Path::new("custom")).unwrap_err(),
            expected
        );
        assert_eq!(f.resolve().root.module.unwrap().name, "new");

        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        let error = read_root_module(&f.root, &f.options()).unwrap_err();
        assert_eq!(error, bzlmod::evaluate(&path).unwrap_err());
        assert!(error.contains("cannot read MODULE file"), "{error}");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            read_root_module(&f.root, &f.options()).unwrap_err(),
            bzlmod::evaluate(&path).unwrap_err()
        );
        let missing_root = f.base.join("absent-root");
        let error = read_root_module(&missing_root, &f.options()).unwrap_err();
        assert!(
            error.contains("cannot resolve root module directory"),
            "{error}"
        );
        let file_root = f.base.join("not-a-directory");
        std::fs::write(&file_root, "").unwrap();
        let error = read_root_module(&file_root, &f.options()).unwrap_err();
        assert!(
            error.contains("root module path is not a directory"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_module_reader_keeps_canonical_root_and_os_symlink_read_semantics() {
        let f = Fixture::new("module(name='original')");
        let alias = f.base.join("root-alias");
        std::os::unix::fs::symlink(&f.root, &alias).unwrap();
        let snapshot = read_root_module(&alias, &f.options()).unwrap();
        assert_eq!(snapshot.root_path, std::fs::canonicalize(&f.root).unwrap());
        std::fs::remove_file(&alias).unwrap();
        std::fs::remove_file(f.root.join("MODULE.bazel")).unwrap();
        assert_eq!(
            resolve_from_root_snapshot(&snapshot, &f.options(), Path::new("custom"))
                .unwrap()
                .root
                .module
                .unwrap()
                .name,
            "original"
        );
        std::os::unix::fs::symlink("absent-target", f.root.join("MODULE.bazel")).unwrap();
        let snapshot = read_root_module(&f.root, &f.options()).unwrap();
        let expected = bzlmod::evaluate(&f.root.join("MODULE.bazel")).unwrap_err();
        assert!(matches!(snapshot.module, RootModulePresence::Missing(error) if error == expected));
    }

    #[test]
    fn root_module_reader_uses_root_builtin_injection_without_discovery() {
        let f = Fixture::new("module(name='root')\nbazel_dep(name='missing',version='1')");
        for ignore_dev_dependencies in [false, true] {
            let options = ResolverOptions {
                builtin_profile: BuiltinProfile::Bazel93Builtins,
                ignore_dev_dependencies,
                ..f.options()
            };
            let snapshot = read_root_module(&f.root, &options).unwrap();
            let RootModulePresence::Present(module) = snapshot.module else {
                panic!("expected recorded root");
            };
            assert_eq!(module.dependencies.len(), 1);
            assert_eq!(module.dependencies[0].name, "missing");
            assert_eq!(module.implicit_dependencies.len(), 1);
            assert_eq!(module.implicit_dependencies[0].name, "bazel_tools");
            assert!(!f.root.join("bazel-rs-out").exists());
        }
    }

    #[test]
    fn root_module_reader_rejects_builtin_alias_collisions_in_both_profiles_and_dev_contexts() {
        let f = Fixture::new("");
        for source in [
            "module(name='bazel_tools')",
            "module(name='root',repo_name='bazel_tools')",
            "bazel_dep(name='bazel_tools',version='1')",
            "bazel_dep(name='other',repo_name='bazel_tools',dev_dependency=True)",
            "e=use_extension('//:e.bzl','e')\nuse_repo(e,'bazel_tools')",
            "e=use_extension('//:e.bzl','e',dev_dependency=True)\nuse_repo(e,bazel_tools='exported')",
            "r=use_repo_rule('//:r.bzl','r')\nr(name='bazel_tools')",
        ] {
            std::fs::write(f.root.join("MODULE.bazel"), source).unwrap();
            for ignore_dev_dependencies in [false, true] {
                let options = ResolverOptions {
                    builtin_profile: BuiltinProfile::Bazel93Builtins,
                    ignore_dev_dependencies,
                    ..f.options()
                };
                let error = read_root_module(&f.root, &options).unwrap_err();
                assert!(
                    error.starts_with("The repo name 'bazel_tools' cannot be defined as a built-in dependency at <builtin> as it is already defined ")
                        && error.ends_with(", 'bazel_tools' is a built-in dependency and cannot be used by any 'bazel_dep' or 'use_repo' directive"),
                    "{source}: {error}"
                );
                // ModuleThreadContext.buildModule (:383-401) reserves the
                // name in every profile: the explicit one fails identically.
                let explicit = ResolverOptions {
                    builtin_profile: BuiltinProfile::ExplicitModules,
                    ..options
                };
                assert_eq!(read_root_module(&f.root, &explicit).unwrap_err(), error);
            }
        }
    }

    #[test]
    fn root_module_public_graph_entry_validates_registry_options_before_reading() {
        let f = Fixture::new("UnknownRootSymbol\n");
        let options = ResolverOptions {
            registries: vec![Registry::parse("https://example.invalid").unwrap()],
            ..Default::default()
        };
        let expected = options.validate_registries().unwrap_err();
        for root in [&f.root, &f.base.join("absent-root")] {
            assert_eq!(resolve(root, &options).unwrap_err(), expected);
            assert_eq!(
                resolve_with_source_cache(root, &options, Path::new("custom")).unwrap_err(),
                expected
            );
        }
    }

    #[test]
    fn diamond_upgrades_and_repository_mappings_are_strict() {
        let f = Fixture::new(
            "module(name='root',repo_name='main')\nbazel_dep(name='a',version='1',repo_name='first')\nbazel_dep(name='b',version='1')",
        );
        f.module("a", "1", "bazel_dep(name='c',version='1',repo_name='see')");
        f.module("b", "1", "bazel_dep(name='c',version='2')");
        f.module("c", "1", "");
        f.raw_module(
            "c",
            "2",
            "module(name='c',version='2',repo_name='legacy_c')",
        );
        let graph = f.resolve();
        assert_eq!(graph.modules.len(), 3);
        assert_eq!(graph.modules["c+"].version, "2");
        assert_eq!(
            graph.root_mapping,
            BTreeMap::from([
                ("".to_owned(), "".to_owned()),
                ("main".to_owned(), "".to_owned()),
                ("first".to_owned(), "a+".to_owned()),
                ("b".to_owned(), "b+".to_owned()),
                ("bazel_tools".to_owned(), "bazel_tools".to_owned())
            ])
        );
        // ModuleThreadContext.buildModule (:383-401): every module sees the
        // built-in, also in the explicit-module profile (no module entry).
        for module in graph.modules.values() {
            assert_eq!(module.mapping["bazel_tools"], "bazel_tools");
        }
        assert!(!graph.modules.contains_key("bazel_tools"));
        assert_eq!(graph.modules["a+"].mapping["see"], "c+");
        assert!(!graph.modules["a+"].mapping.contains_key("b"));
        assert!(!graph.root_mapping.contains_key("c"));
        assert_eq!(graph.modules["c+"].mapping["legacy_c"], "c+");
        assert_eq!(graph.modules["c+"].mapping.get(""), None);
        assert!(!graph.modules["c+"].mapping.contains_key("c"));
    }

    #[test]
    fn non_root_bazel_tools_extension_usages_resolve_without_discovering_the_builtin() {
        // The rules_jvm_external 6.7 shape (N51): BazelDepGraphFunction
        // (:97-137) resolves every module's extension labels with its
        // bazel_dep mapping, which always includes @bazel_tools.
        let f = Fixture::new("module(name='root')\nbazel_dep(name='a',version='1')");
        f.module(
            "a",
            "1",
            "e=use_extension('@bazel_tools//tools/android:android_extensions.bzl','remote_android_tools_extensions')\nuse_repo(e,'android_tools')\nh=use_repo_rule('@bazel_tools//tools/build_defs/repo:http.bzl','http_file')\nh(name='never',urls=['https://example.invalid/x'])",
        );
        let graph = f.resolve();
        assert_eq!(graph.modules["a+"].mapping["bazel_tools"], "bazel_tools");
        assert!(!graph.modules.contains_key("bazel_tools"));
        let catalog = crate::repository_catalog::build(&graph, false).unwrap();
        assert_eq!(
            catalog.usage_extension_ids.iter().collect::<Vec<_>>(),
            ["@@bazel_tools//tools/android:android_extensions.bzl%remote_android_tools_extensions"]
        );
        // The direct declaration keeps its raw label until demanded.
        assert_eq!(catalog.repositories.len(), 1);
    }

    #[test]
    fn prunes_old_version_edges_but_uses_full_preselection_versions() {
        let f = Fixture::new("bazel_dep(name='a',version='1')\nbazel_dep(name='b',version='1')");
        f.module(
            "a",
            "1",
            "bazel_dep(name='removed',version='1')\nbazel_dep(name='c',version='9')",
        );
        f.module(
            "a",
            "2",
            "bazel_dep(name='added',version='1')\nbazel_dep(name='c',version='1')",
        );
        f.module("b", "1", "bazel_dep(name='a',version='2')");
        f.module("removed", "1", "");
        f.module("added", "1", "");
        f.module("c", "1", "");
        f.module("c", "9", "");
        let graph = f.resolve();
        assert_eq!(graph.modules["a+"].version, "2");
        assert!(!graph.modules.contains_key("removed+"));
        assert!(graph.modules.contains_key("added+"));
        // c@9 was introduced by the now-pruned a@1, but still wins MVS.
        assert_eq!(graph.modules["c+"].version, "9");
        assert!(!graph.modules["a+"].mapping.contains_key("removed"));
    }

    #[test]
    fn root_local_override_applies_transitively_and_nonroot_overrides_are_ignored() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nlocal_path_override(module_name='c',path='overrides/c')",
        );
        f.module("a", "1", "bazel_dep(name='c',version='123')\nlocal_path_override(module_name='c',path='/not/used')");
        let path = f.local(
            "overrides/c",
            "module(name='c',version='99')\nbazel_dep(name='d',version='1')",
        );
        f.module("d", "1", "");
        let graph = f.resolve();
        assert_eq!(graph.modules["c+"].source, ModuleSource::LocalPath(path));
        assert_eq!(graph.modules["c+"].version, "");
        assert_eq!(
            graph.modules["c+"].module.module.as_ref().unwrap().version,
            "99"
        );
        assert_eq!(graph.modules["c+"].mapping["d"], "d+");
        assert!(graph.modules["a+"].module.overrides.is_empty());
    }

    #[test]
    fn pin_redirects_requests_before_loading_and_matches_alias_sensitive_downgrade_check() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nbazel_dep(name='c',version='900',repo_name='see')\nsingle_version_override(module_name='c',version='2')",
        );
        f.module("a", "1", "bazel_dep(name='c',version='999')");
        f.module("c", "2", "");
        let graph = f.resolve();
        assert_eq!(graph.modules["c+"].version, "2");
        assert_eq!(graph.modules["a+"].mapping["c"], "c+");
        std::fs::write(f.root.join("MODULE.bazel"), "bazel_dep(name='c',version='900')\nsingle_version_override(module_name='c',version='2')").unwrap();
        f.fails("lower than");
    }

    #[test]
    fn root_development_dependencies_are_optional_and_nonroot_ones_are_excluded() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nbazel_dep(name='dev',version='1',dev_dependency=True)",
        );
        f.module(
            "a",
            "1",
            "bazel_dep(name='missing',version='1',dev_dependency=True)",
        );
        f.module("dev", "1", "");
        let graph = f.resolve();
        assert!(graph.modules.contains_key("dev+"));
        assert!(!graph.modules["a+"].mapping.contains_key("missing"));
        let mut opts = f.options();
        opts.ignore_dev_dependencies = true;
        let graph = resolve(&f.root, &opts).unwrap();
        assert!(!graph.modules.contains_key("dev+"));
        assert!(!graph.root_mapping.contains_key("dev"));
        assert_eq!(graph.root.dependencies.len(), 2);
        assert_eq!(graph.modules["a+"].module.dependencies.len(), 1);
    }

    #[test]
    fn root_and_module_cycles_terminate_without_fetching_root() {
        let f = Fixture::new("module(name='root',version='1')\nbazel_dep(name='a',version='1')");
        f.module("a", "1", "bazel_dep(name='root',version='987',repo_name='back')\nbazel_dep(name='b',version='1')");
        f.module("b", "1", "bazel_dep(name='a',version='1')");
        let graph = f.resolve();
        assert_eq!(graph.modules.len(), 2);
        assert_eq!(graph.modules["a+"].mapping["back"], "");
        assert_eq!(graph.modules["b+"].mapping["a"], "a+");
    }

    #[test]
    fn declared_compatibility_levels_and_maxima_are_noops_in_bazel_9_3() {
        let f = Fixture::new("bazel_dep(name='a',version='1')\nbazel_dep(name='c',version='2')");
        f.module(
            "a",
            "1",
            "bazel_dep(name='c',version='1',max_compatibility_level=-123)",
        );
        f.module("c", "1", "");
        f.raw_module(
            "c",
            "2",
            "module(name='c',version='2',compatibility_level=1)",
        );
        let graph = f.resolve();
        assert_eq!(graph.modules["c+"].version, "2");
        assert_eq!(graph.modules["c+"].compatibility_level, 0);
        assert_eq!(
            graph.modules["c+"]
                .module
                .module
                .as_ref()
                .unwrap()
                .compatibility_level,
            1
        );
        std::fs::write(
            f.root.join("MODULE.bazel"),
            "bazel_dep(name='a',version='1')\nbazel_dep(name='b',version='1')",
        )
        .unwrap();
        f.module("b", "1", "bazel_dep(name='a',version='2')");
        f.module("a", "2", "bazel_dep(name='c',version='2')");
        let graph = f.resolve();
        assert_eq!(graph.modules["c+"].compatibility_level, 0);
        assert_eq!(graph.modules["c+"].version, "2");
    }

    #[test]
    fn relaxed_versions_follow_bazel_identifier_order_and_ignore_build_metadata() {
        let ordered = [
            "1.0-pre.2",
            "1.0-pre.10",
            "1.0-pre.alpha",
            "1.0",
            "1.0.1",
            "1.1",
            "1.10",
            "1.a",
            "2",
            "10",
            "a",
            "",
        ];
        for pair in ordered.windows(2) {
            assert!(
                Version::parse(pair[0]).unwrap() < Version::parse(pair[1]).unwrap(),
                "{pair:?}"
            );
        }
        assert_eq!(
            Version::parse("1.0+foo").unwrap(),
            Version::parse("1.0+bar").unwrap()
        );
        assert!(Version::parse("1.01").unwrap() < Version::parse("1.1").unwrap());
        assert!(Version::parse("18446744073709551615").is_ok());
        for invalid in [
            "1..0",
            "1_2",
            "1-",
            "1+",
            "1/2",
            "1-rc..1",
            "18446744073709551616",
            "1+a+b",
        ] {
            assert!(Version::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn declared_extension_versions_share_normalization_without_selection_rewriting() {
        for (declared, normalized) in [
            ("", ""),
            ("1.2+build", "1.2"),
            ("01.2-rc.3+meta", "01.2-rc.3"),
            ("release.2", "release.2"),
        ] {
            assert_eq!(normalize_declared_version(declared).unwrap(), normalized);
        }
        for invalid in ["1..2", "1+", "1+a+b"] {
            assert!(normalize_declared_version(invalid).is_err());
        }
    }

    #[test]
    fn prerelease_selection_and_normalized_registry_paths() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nbazel_dep(name='c',version='1.0-rc.2+build')",
        );
        f.module("a", "1", "bazel_dep(name='c',version='1.0-rc.10')");
        f.module("c", "1.0-rc.2", "");
        f.module("c", "1.0-rc.10", "");
        assert_eq!(f.resolve().modules["c+"].version, "1.0-rc.10");
    }

    #[test]
    fn registry_override_and_ordered_fallback_keep_local_semantics() {
        let f = Fixture::new("bazel_dep(name='a',version='1')");
        f.module("a", "1", "");
        let empty = f.base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let opts = ResolverOptions {
            registries: vec![empty.clone().into(), f.registry.clone().into()],
            ignore_dev_dependencies: false,
            ..Default::default()
        };
        assert!(resolve(&f.root, &opts).unwrap().modules.contains_key("a+"));
        std::fs::write(f.root.join("MODULE.bazel"), format!("bazel_dep(name='a',version='1')\nsingle_version_override(module_name='a',registry={:?})", format!("file://{}", f.registry.display()))).unwrap();
        let graph = resolve(
            &f.root,
            &ResolverOptions {
                registries: vec![empty.into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(graph.modules["a+"].version, "1");
        assert_eq!(
            Registry::parse("file:///tmp/a%20b").unwrap(),
            PathBuf::from("/tmp/a b").into()
        );
        assert!(matches!(
            Registry::parse("https://example.invalid").unwrap(),
            Registry::Url(_)
        ));
        assert!(Registry::parse("file://remote.example/x").is_err());
        assert!(Registry::parse("file:///tmp/%xx").is_err());
    }

    #[test]
    fn missing_malformed_and_mismatched_module_files_are_errors() {
        let f = Fixture::new("bazel_dep(name='a',version='1')");
        f.fails("was not found");
        f.raw_module("a", "1", "module(name='wrong',version='1')");
        f.fails("module name mismatch");
        f.raw_module("a", "1", "module(name='a',version='2')");
        f.fails("module version mismatch");
        f.raw_module("a", "1", "bazel_dep(name='b',version='1')");
        f.fails("must declare module()");
        f.raw_module("a", "1", "module(");
        assert!(resolve(&f.root, &f.options()).is_err());
        std::fs::write(f.root.join("MODULE.bazel"), "bazel_dep(name='a')").unwrap();
        f.fails("no registry version");
    }

    #[test]
    fn yanked_selected_versions_fail_but_pruned_versions_do_not() {
        let f = Fixture::new("bazel_dep(name='a',version='1')\nbazel_dep(name='b',version='1')");
        f.module("a", "1", "");
        f.module("a", "2", "");
        f.module("b", "1", "bazel_dep(name='a',version='2')");
        f.metadata("a", r#"{"yanked_versions":{"1":"old security bug"}}"#);
        assert_eq!(f.resolve().modules["a+"].version, "2");
        f.metadata("a", r#"{"yanked_versions":{"2":"security bug"}}"#);
        f.fails("Yanked version detected in your resolved dependency graph: a@2, for the reason: security bug.");
        f.metadata("a", "not json");
        f.fails("invalid registry metadata");
        f.metadata("a", r#"{"yanked_versions":[]}"#);
        f.fails("yanked_versions must be an object");
    }

    #[test]
    fn non_module_patches_leave_discovery_bytes_unchanged_without_source_descriptor() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nsingle_version_override(module_name='a',patches=['//:fix.patch'],patch_strip=1)",
        );
        let original = "# exact registry bytes\r\nmodule(name='a',version='1')\r\n";
        f.raw_module("a", "1", original);
        f.patch(
            "fix.patch",
            "--- a/src/file\n+++ b/src/file\n@@ -1 +1 @@\n-before\n+after\n",
        );
        let graph = f.resolve();
        let ModuleSource::Registry {
            module_file,
            evaluated_module_file,
            local_patches,
            ..
        } = &graph.modules["a+"].source
        else {
            panic!()
        };
        assert_eq!(module_file, original.as_bytes());
        assert_eq!(evaluated_module_file, module_file);
        assert!(local_patches.has_transformations());
        assert_eq!(graph.modules.len(), 1);
        assert!(!f.root.join("bazel-rs-out").exists());
        assert!(!f.registry.join("modules/a/1/source.json").exists());
    }

    #[test]
    fn ordered_module_patches_add_dependencies_before_mvs_and_snapshot_inputs() {
        let f = Fixture::new(
            "module(name='root',repo_name='self')\nbazel_dep(name='a',version='1')\nbazel_dep(name='c',version='1')\nsingle_version_override(module_name='a',patches=['@self//:first.patch','@@//:second.patch'],patch_strip=1)",
        );
        let original = "module(name='a',version='1')\n";
        f.raw_module("a", "1", original);
        for version in ["1", "2", "3"] {
            f.module("c", version, "");
        }
        f.patch("first.patch", "--- a/MODULE.bazel\n+++ b/MODULE.bazel\n@@ -1 +1,2 @@\n module(name='a',version='1')\n+bazel_dep(name='c',version='2')\n");
        let second = |version| {
            format!(
                "--- a/MODULE.bazel\n+++ b/MODULE.bazel\n@@ -2 +2 @@\n-bazel_dep(name='c',version='2')\n+bazel_dep(name='c',version='{version}',repo_name='see')\n"
            )
        };
        f.patch("second.patch", &second("3"));
        let graph = f.resolve();
        assert_eq!(graph.modules["c+"].version, "3");
        assert_eq!(graph.modules["a+"].mapping["see"], "c+");
        let ModuleSource::Registry {
            module_file,
            evaluated_module_file,
            local_patches,
            ..
        } = &graph.modules["a+"].source
        else {
            panic!()
        };
        assert_eq!(module_file, original.as_bytes());
        assert_eq!(
            evaluated_module_file,
            format!("{original}bazel_dep(name='c',version='3',repo_name='see')\n").as_bytes()
        );
        let identity = local_patches.cache_identity();
        f.patch("second.patch", &second("2"));
        assert_eq!(
            local_patches.apply_module(module_file).unwrap(),
            *evaluated_module_file
        );
        assert_eq!(local_patches.cache_identity(), identity);
        assert_eq!(
            std::fs::read(f.registry.join("modules/a/1/MODULE.bazel")).unwrap(),
            *module_file
        );
        let fresh = f.resolve();
        assert_eq!(fresh.modules["c+"].version, "2");
        let ModuleSource::Registry {
            local_patches: fresh_patches,
            ..
        } = &fresh.modules["a+"].source
        else {
            panic!()
        };
        assert_ne!(fresh_patches.cache_identity(), identity);
    }

    #[test]
    fn commands_external_patches_and_strip_only_do_not_change_discovery() {
        for options in [
            "patch_cmds=['touch command-ran']",
            "patches=['@@external+//missing:fix.patch']",
            "patch_strip=7",
        ] {
            let f = Fixture::new(&format!(
                "bazel_dep(name='a',version='1')\nsingle_version_override(module_name='a',{options})"
            ));
            f.module("a", "1", "");
            let graph = f.resolve();
            let ModuleSource::Registry {
                module_file,
                evaluated_module_file,
                local_patches,
                ..
            } = &graph.modules["a+"].source
            else {
                panic!()
            };
            assert_eq!(module_file, evaluated_module_file);
            assert_eq!(
                local_patches.has_transformations(),
                !options.starts_with("patch_strip")
            );
            assert!(!f.root.join("command-ran").exists());
            assert!(!f.root.join("bazel-rs-out").exists());
        }
    }

    #[test]
    fn patched_declared_metadata_is_validated_not_original_metadata() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nsingle_version_override(module_name='a',patches=[':fix.patch'],patch_strip=1)",
        );
        f.raw_module("a", "1", "module(name='wrong',version='9')\n");
        f.patch("fix.patch", "--- a/MODULE.bazel\n+++ b/MODULE.bazel\n@@ -1 +1 @@\n-module(name='wrong',version='9')\n+module(name='a',version='1')\n");
        assert_eq!(f.resolve().modules["a+"].name, "a");
        f.patch("fix.patch", "--- a/MODULE.bazel\n+++ b/MODULE.bazel\n@@ -1 +1 @@\n-module(name='wrong',version='9')\n+module(name='a',version='2')\n");
        f.fails("module version mismatch");
    }

    #[test]
    fn malformed_non_module_sections_and_unsafe_paths_fail_discovery() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nsingle_version_override(module_name='a',patches=[':fix.patch'],patch_strip=1)",
        );
        f.module("a", "1", "");
        // PatchUtil.applyToSingleFile checks every section's format and paths
        // (ModuleFileFunction.java:944-951).
        for (patch, message) in [
            (
                "--- a/src/file\n+++ b/src/file\n@@ -1,2 +1 @@\n-old\n+new\n",
                "to module file: Expecting more chunk line at line 6",
            ),
            (
                "--- a/../escape\n+++ b/../escape\n@@ -1 +1 @@\n-old\n+new\n",
                "to module file: Cannot patch file outside of external repository (/module), file path = \"../escape\" at line 1",
            ),
        ] {
            f.patch("fix.patch", patch);
            f.fails("error applying single_version_override patch ");
            f.fails(message);
        }
        // Mode changes of other files are skipped, as in Bazel.
        f.patch(
            "fix.patch",
            "diff --git a/src/file b/src/file\nold mode 100644\nnew mode 100755\n",
        );
        f.resolve();
        f.patch("fix.patch", "--- a/MODULE.bazel\n+++ b/MODULE.bazel\n@@ -1,3 +1,3 @@\n x\n-not the original\n+module(name='a',version='1')\n y\n");
        f.fails("to module file: in patch applied to /module/MODULE.bazel: Index 1 out of bounds for length 1, error applying change near line 1");
    }

    #[test]
    fn patch_labels_use_root_package_and_effective_self_alias() {
        let f = Fixture::new(
            "module(name='root',repo_name='self')\nbazel_dep(name='a',version='1')\nsingle_version_override(module_name='a',patches=['@self//:fix.patch'],patch_strip=1)",
        );
        f.module("a", "1", "");
        f.fails("missing a regular BUILD.bazel or BUILD");
        std::fs::write(f.root.join("BUILD"), "").unwrap();
        f.fails("cannot access patch file");
        f.patch(
            "fix.patch",
            "--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n",
        );
        assert_eq!(f.resolve().modules.len(), 1);
        std::fs::write(f.root.join("MODULE.bazel"), "module(name='root',repo_name='self')\nbazel_dep(name='a',version='1')\nsingle_version_override(module_name='a',patches=['@root//:fix.patch'])").unwrap();
        f.fails("unknown apparent repository");
        let mut options = f.options();
        options.ignore_dev_dependencies = true;
        assert_eq!(resolve(&f.root, &options).unwrap().modules.len(), 1);
    }

    #[test]
    fn unsupported_fetching_is_never_silently_ignored() {
        for (source, expected) in [
            (
                "bazel_dep(name='a',version='1')\ngit_override(module_name='a',remote='r',tag='v1')",
                "git_override",
            ),
            (
                "bazel_dep(name='a',version='1')\narchive_override(module_name='a',urls='https://invalid.invalid/a.zip')",
                "archive_override",
            ),
            (
                "bazel_dep(name='a',version='1')\nsingle_version_override(module_name='a',registry='https://invalid.invalid')",
                "--lockfile_mode=off is required for remote registries",
            ),
        ] {
            let f = Fixture::new(source);
            f.fails(expected);
        }
        let f = Fixture::new("bazel_dep(name='a',version='1',repo_name=None,dev_dependency=True)");
        let graph = resolve(
            &f.root,
            &ResolverOptions {
                ignore_dev_dependencies: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(graph.modules.is_empty());
    }

    #[test]
    fn modules_in_bfs_order_follow_dependency_declarations() {
        use crate::bzlmod::{Dependency, DependencyRepoName};
        let dependency = |name: &str, repo_name: DependencyRepoName| Dependency {
            name: name.into(),
            version: "1.0".into(),
            repo_name,
            ..Default::default()
        };
        let module = |name: &str, deps: Vec<Dependency>, mapping: &[(&str, &str)]| {
            (
                format!("{name}+"),
                ResolvedModule {
                    name: name.into(),
                    version: "1.0".into(),
                    compatibility_level: 0,
                    canonical_name: format!("{name}+"),
                    module: ModuleFile {
                        dependencies: deps,
                        ..Default::default()
                    },
                    mapping: mapping
                        .iter()
                        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                        .collect(),
                    source: ModuleSource::LocalPath(PathBuf::from("/x")),
                },
            )
        };
        // root -> b, a (declaration order); b -> c, a; a -> d; nodep e.
        let graph = ResolvedGraph {
            root: ModuleFile {
                dependencies: vec![
                    dependency("b", DependencyRepoName::Default),
                    dependency("a", DependencyRepoName::Explicit("aa".into())),
                    dependency("e", DependencyRepoName::Nodep),
                ],
                ..Default::default()
            },
            modules: BTreeMap::from([
                module(
                    "a",
                    vec![dependency("d", DependencyRepoName::Default)],
                    &[("d", "d+")],
                ),
                module(
                    "b",
                    vec![
                        dependency("c", DependencyRepoName::Default),
                        dependency("a", DependencyRepoName::Default),
                    ],
                    &[("c", "c+"), ("a", "a+")],
                ),
                module("c", vec![], &[]),
                module("d", vec![], &[]),
            ]),
            root_mapping: BTreeMap::from([
                (String::new(), String::new()),
                ("b".into(), "b+".into()),
                ("aa".into(), "a+".into()),
            ]),
            inspection: Vec::new(),
        };
        assert_eq!(
            graph
                .modules_in_bfs_order()
                .iter()
                .map(|module| module.name.as_str())
                .collect::<Vec<_>>(),
            ["b", "a", "c", "d"]
        );
    }

    #[test]
    fn extensions_and_registrations_are_retained_without_creating_repositories() {
        let f = Fixture::new(
            "x=use_extension('//:missing.bzl','x')\nx.tag(path='/not/read')\nuse_repo(x,'generated')\nregister_toolchains('@generated//:all')",
        );
        let graph = f.resolve();
        assert!(graph.modules.is_empty());
        assert!(!graph.root_mapping.contains_key("generated"));
        assert_eq!(
            graph.root.extension_usages[0].tags[0].attributes["path"],
            "/not/read"
        );
        assert_eq!(graph.root.registrations[0].labels, ["@generated//:all"]);
    }

    #[test]
    fn repo_rule_recording_uses_root_and_registry_dependency_contexts_without_mappings() {
        let calls = "r=use_repo_rule('raw invalid label','raw invalid symbol')\nr(name='prod')\nr(name='dev',dev_dependency=True)";
        let f = Fixture::new(&format!("bazel_dep(name='a',version='1')\n{calls}"));
        // Ignored calls must neither serialize the proxy nor reserve prod.
        f.module(
            "a",
            "1",
            &format!("{calls}\nr(name='prod',dev_dependency=True,unsupported=r)"),
        );
        for ignore_dev_dependencies in [false, true] {
            let mut options = f.options();
            options.ignore_dev_dependencies = ignore_dev_dependencies;
            let graph = resolve(&f.root, &options).unwrap();
            let root = &graph.root.extension_usages[0];
            assert!(root.identity.is_repo_rule());
            assert_eq!(root.tags.len(), if ignore_dev_dependencies { 1 } else { 2 });
            assert_eq!(root.tags.len(), root.imports.len());
            assert_eq!(root.tags.len(), root.declarations.len());
            let dependency = &graph.modules["a+"];
            let usage = &dependency.module.extension_usages[0];
            assert_eq!(usage.tags.len(), 1);
            assert_eq!(usage.imports.len(), 1);
            assert_eq!(usage.declarations.len(), 1);
            assert_eq!(usage.imports[0].local_name, "prod");
            for name in ["prod", "dev"] {
                assert!(!graph.root_mapping.contains_key(name));
                assert!(!dependency.mapping.contains_key(name));
                assert!(!graph.modules.contains_key(name));
            }
        }
    }

    #[test]
    fn repo_rule_local_dependencies_skip_dev_only_usages_and_still_validate_names() {
        let f = Fixture::new(
            "bazel_dep(name='a')\nlocal_path_override(module_name='a',path='local-a')",
        );
        f.local("local-a", "module(name='a')\nr=use_repo_rule('invalid','symbol')\nr(name='dev',dev_dependency=True,unsupported=r)");
        let graph = f.resolve();
        assert!(graph.modules["a+"].module.extension_usages.is_empty());
        assert!(!graph.modules["a+"].mapping.contains_key("dev"));
        f.local("local-a", "module(name='a')\nr=use_repo_rule('invalid','symbol')\nr(name='_x',dev_dependency=True,unsupported=r)");
        f.fails("invalid repository name");
    }

    #[test]
    fn ignore_dev_dependencies_also_disables_root_overrides() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nlocal_path_override(module_name='a',path='local')\nmultiple_version_override(module_name='unused',versions=['1','2'])",
        );
        f.module("a", "1", "");
        let mut options = f.options();
        options.ignore_dev_dependencies = true;
        let graph = resolve(&f.root, &options).unwrap();
        assert_eq!(graph.modules["a+"].version, "1");
        assert!(matches!(
            graph.modules["a+"].source,
            ModuleSource::Registry { .. }
        ));
        // Contextually ignored overrides are not recorded as active metadata.
        assert!(graph.root.overrides.is_empty());
    }

    #[test]
    fn nonexistent_and_self_overrides_and_duplicate_selected_aliases_fail() {
        let f = Fixture::new("local_path_override(module_name='absent',path='not-read')");
        f.fails("override on nonexistent module");
        std::fs::write(
            f.root.join("MODULE.bazel"),
            "module(name='root')\nlocal_path_override(module_name='root',path='not-read')",
        )
        .unwrap();
        f.fails("root module");
        std::fs::write(f.root.join("MODULE.bazel"), "bazel_dep(name='a',version='1',repo_name='first')\nbazel_dep(name='a',version='2',repo_name='second')").unwrap();
        f.module("a", "1", "");
        f.module("a", "2", "");
        f.fails("duplicate resolved dependency");
    }

    #[test]
    fn explicit_builtin_dependency_reports_missing_capability() {
        // Bazel rejects the declaration while recording the MODULE file.
        let f = Fixture::new("bazel_dep(name='bazel_tools')");
        f.fails("already defined by a bazel_dep at ");
    }

    fn builtin_options(f: &Fixture) -> ResolverOptions {
        ResolverOptions {
            builtin_profile: BuiltinProfile::Bazel93Builtins,
            ..f.options()
        }
    }

    #[test]
    fn builtin_profile_discovers_genuine_closure_without_extracting_sources() {
        let f = Fixture::new("");
        let error = resolve(&f.root, &builtin_options(&f)).unwrap_err();
        assert!(
            error.contains("module rules_license@1.0.0 was not found"),
            "{error}"
        );
        assert!(!f.root.join("bazel-rs-out").exists());
        assert!(f.resolve().modules.is_empty());
    }

    #[test]
    fn embedded_builtin_metadata_is_the_full_module_not_a_synthetic_stub() {
        let f = Fixture::new("");
        let options = builtin_options(&f);
        let root = ModuleFile::default();
        let overrides = BTreeMap::new();
        let discovery = Discovery {
            root_path: f.root.clone(),
            source_cache: &f.base,
            options: &options,
            root: &root,
            overrides: &overrides,
            use_embedded_builtin: true,
            prefetched: Default::default(),
        };
        let (module, source) = discovery.load("bazel_tools", &Version::default()).unwrap();
        assert_eq!(
            source,
            ModuleSource::Embedded(crate::builtin_tools::BuiltinId::BazelTools93)
        );
        assert_eq!(module.module.as_ref().unwrap().name, "bazel_tools");
        assert!(module.implicit_dependencies.is_empty());
        assert_eq!(
            module
                .dependencies
                .iter()
                .filter(|d| d.effective_repo_name().is_some())
                .map(|d| (d.name.as_str(), d.version.as_str()))
                .collect::<Vec<_>>(),
            [
                ("rules_license", "1.0.0"),
                ("buildozer", "8.5.1"),
                ("platforms", "1.0.0"),
                ("zlib", "1.3.1.bcr.5"),
                ("protobuf", "33.4"),
                ("rules_java", "9.1.0"),
                ("rules_cc", "0.2.17"),
                ("rules_python", "1.7.0"),
                ("rules_shell", "0.6.1"),
                ("apple_support", "2.5.2"),
            ]
        );
        assert_eq!(
            module
                .dependencies
                .iter()
                .filter(|d| d.effective_repo_name().is_none())
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            ["bazel_features", "rules_apple", "rules_swift", "abseil-cpp"]
        );
        assert_eq!(module.extension_usages.len(), 5);
        let declared = bzlmod::evaluate_source(
            "@bazel_tools//:MODULE.bazel",
            std::str::from_utf8(crate::builtin_tools::module_bytes())
                .unwrap()
                .to_owned(),
        )
        .unwrap();
        assert_eq!(module, declared);
        assert!(!f.root.join("bazel-rs-out").exists());
    }

    #[test]
    fn builtin_default_key_translation_does_not_rewrite_user_registry_overrides() {
        let f = Fixture::new("");
        let options = builtin_options(&f);
        let root = ModuleFile::default();
        let dependency = Dependency {
            name: "bazel_tools".to_owned(),
            version: "7".to_owned(),
            ..Default::default()
        };
        for (override_value, expected) in [
            (None, ""),
            (
                Some(ModuleOverride::SingleVersion {
                    version: "9".to_owned(),
                    registry: String::new(),
                    patches: Default::default(),
                }),
                "9",
            ),
            (
                Some(ModuleOverride::SingleVersion {
                    version: String::new(),
                    registry: "file:///unused".to_owned(),
                    patches: Default::default(),
                }),
                "7",
            ),
            (
                Some(ModuleOverride::MultipleVersion {
                    versions: vec!["7".to_owned(), "9".to_owned()],
                    registry: String::new(),
                }),
                "7",
            ),
            (
                Some(ModuleOverride::LocalPath {
                    path: "unused".to_owned(),
                }),
                "",
            ),
        ] {
            let overrides: BTreeMap<_, _> = override_value
                .into_iter()
                .map(|v| ("bazel_tools".to_owned(), v))
                .collect();
            let discovery = Discovery {
                root_path: f.root.clone(),
                source_cache: &f.base,
                options: &options,
                root: &root,
                use_embedded_builtin: !overrides.contains_key("bazel_tools"),
                overrides: &overrides,
                prefetched: Default::default(),
            };
            assert_eq!(
                discovery.dependency_key(&dependency).unwrap(),
                Key::Module {
                    name: "bazel_tools".to_owned(),
                    version: Version::parse(expected).unwrap()
                }
            );
            let ordinary = Dependency {
                name: "ordinary".to_owned(),
                ..dependency.clone()
            };
            assert_eq!(
                discovery.dependency_key(&ordinary).unwrap(),
                Key::Module {
                    name: "ordinary".to_owned(),
                    version: Version::parse("7").unwrap()
                }
            );
        }
    }

    #[test]
    fn builtin_user_overrides_use_normal_registry_and_local_evaluation() {
        for registry in [false, true] {
            let override_source = if registry {
                "single_version_override(module_name='bazel_tools',version='9')"
            } else {
                "local_path_override(module_name='bazel_tools',path='tools')"
            };
            let source = format!("bazel_dep(name='a',version='1')\n{override_source}");
            let f = Fixture::new(&source);
            f.module("a", "1", "");
            // An explicit user override may supply its own MODULE. Production
            // default discovery above always evaluates the genuine bundled one.
            f.local("tools", "module(name='bazel_tools',version='9')");
            f.module("bazel_tools", "9", "");
            let graph = resolve(&f.root, &builtin_options(&f)).unwrap();
            assert_eq!(graph.root_mapping["bazel_tools"], "bazel_tools");
            assert_eq!(graph.modules["a+"].mapping["bazel_tools"], "bazel_tools");
            let builtin = &graph.modules["bazel_tools"];
            assert_eq!(builtin.mapping["bazel_tools"], "bazel_tools");
            assert!(builtin.module.implicit_dependencies.is_empty());
            assert_eq!(builtin.version, if registry { "9" } else { "" });
            assert_eq!(
                graph.root.dependencies,
                bzlmod::evaluate(&f.root.join("MODULE.bazel"))
                    .unwrap()
                    .dependencies
            );
            assert_eq!(graph.modules["a+"].module.implicit_dependencies.len(), 1);
            if let ModuleSource::Registry {
                module_file,
                evaluated_module_file,
                ..
            } = &graph.modules["a+"].source
            {
                assert_eq!(module_file, evaluated_module_file);
                assert_eq!(module_file, b"module(name=\"a\",version=\"1\")\n");
            } else {
                panic!("a must retain registry source provenance");
            }
        }
    }

    #[test]
    fn builtin_ignore_dev_drops_user_override_but_not_internal_default() {
        let f =
            Fixture::new("local_path_override(module_name='bazel_tools',path='does-not-exist')");
        let options = ResolverOptions {
            ignore_dev_dependencies: true,
            ..builtin_options(&f)
        };
        let error = resolve(&f.root, &options).unwrap_err();
        assert!(
            error.contains("module rules_license@1.0.0 was not found"),
            "{error}"
        );
    }

    #[test]
    fn builtin_root_declared_name_does_not_exempt_injection_or_default_override() {
        for (source, expected) in [
            (
                "module(name='bazel_tools')",
                "already defined as the current module name",
            ),
            (
                "module(name='bazel_tools',repo_name='other')",
                "overriding the root module",
            ),
        ] {
            let f = Fixture::new(source);
            let error = resolve(&f.root, &builtin_options(&f)).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn discovery_bfs_preserves_declared_order_before_builtin_and_nodeps() {
        let f = Fixture::new("bazel_dep(name='z',version='1')\nbazel_dep(name='a',version='1')");
        let error = resolve(&f.root, &builtin_options(&f)).unwrap_err();
        assert!(error.contains("module z@1 was not found"), "{error}");
        f.module("z", "1", "");
        let error = resolve(&f.root, &builtin_options(&f)).unwrap_err();
        assert!(error.contains("module a@1 was not found"), "{error}");

        let root = bzlmod::evaluate_source_with_builtins("MODULE.bazel", "bazel_dep(name='z',version='1')\nbazel_dep(name='a',version='1')\nlocal_path_override(module_name='bazel_tools',path='tools')".to_owned(), EvaluationContext::default(), BuiltinInjection::AppendBazelTools).unwrap();
        f.module("a", "1", "");
        f.local("tools", "module(name='bazel_tools')");
        let options = builtin_options(&f);
        let discovery = Discovery {
            root_path: f.root.clone(),
            source_cache: &f.base,
            options: &options,
            root: &root,
            overrides: &root.overrides,
            use_embedded_builtin: false,
            prefetched: Default::default(),
        };
        let nodes = discovery.collect().unwrap();
        assert_eq!(
            nodes[&Key::Root]
                .ordered_dependencies
                .iter()
                .map(|(alias, _)| alias.as_str())
                .collect::<Vec<_>>(),
            ["z", "a", "bazel_tools"]
        );
        assert_eq!(
            nodes[&Key::Root]
                .dependencies
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a", "bazel_tools", "z"]
        );
    }

    #[test]
    fn builtin_multiple_selected_versions_keep_well_known_canonical_collision_error() {
        let keys = BTreeSet::from([
            Key::Root,
            Key::Module {
                name: "bazel_tools".to_owned(),
                version: Version::parse("1").unwrap(),
            },
            Key::Module {
                name: "bazel_tools".to_owned(),
                version: Version::parse("2").unwrap(),
            },
        ]);
        assert!(
            canonical_names(&keys, BuiltinProfile::Bazel93Builtins)
                .unwrap_err()
                .contains("canonical repository name collision")
        );
    }

    #[test]
    fn absent_nodep_does_not_introduce_a_name_or_require_a_registry_version() {
        let f = Fixture::new(
            "bazel_dep(name='absent',repo_name=None)\nbazel_dep(name='also_absent',version='99',repo_name=None)",
        );
        let graph = f.resolve();
        assert!(graph.modules.is_empty());
        assert_eq!(
            graph.root_mapping,
            BTreeMap::from([
                (String::new(), String::new()),
                ("bazel_tools".to_owned(), "bazel_tools".to_owned())
            ])
        );
        assert_eq!(graph.root.dependencies.len(), 2);
        // Even an available MODULE is not read merely because a nodep names it.
        f.raw_module("also_absent", "99", "this is not valid Starlark (");
        assert!(f.resolve().modules.is_empty());
    }

    #[test]
    fn fulfilled_nodep_introduces_a_higher_version_and_its_dependencies() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1',repo_name='normal')\nbazel_dep(name='a',version='2',repo_name=None)",
        );
        f.module("a", "1", "");
        f.module("a", "2", "bazel_dep(name='b',version='1')");
        f.module("b", "1", "");
        let graph = f.resolve();
        assert_eq!(graph.modules["a+"].version, "2");
        assert_eq!(graph.modules["a+"].mapping["b"], "b+");
        assert_eq!(graph.root_mapping["normal"], "a+");
        assert!(!graph.root_mapping.contains_key("a"));
        assert!(!graph.root_mapping.contains_key("b"));
        assert_eq!(graph.modules.len(), 2);
    }

    #[test]
    fn fulfilled_nodep_requires_loading_its_requested_version() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nbazel_dep(name='a',version='2',repo_name=None)",
        );
        f.module("a", "1", "");
        f.fails("module a@2 was not found");
    }

    #[test]
    fn nodep_discovery_repeats_until_newly_introduced_names_reach_fixed_point() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nbazel_dep(name='b',version='2',repo_name=None)\nbazel_dep(name='c',version='2',repo_name=None)",
        );
        f.module("a", "1", "bazel_dep(name='b',version='1')");
        f.module("b", "1", "");
        // b@2 is introduced in round 2, introducing c for the first time.
        f.module("b", "2", "bazel_dep(name='c',version='1')");
        f.module("c", "1", "");
        // The root's c@2 nodep is not enabled until round 3.
        f.module("c", "2", "bazel_dep(name='d',version='1')");
        f.module("d", "1", "");
        let graph = f.resolve();
        assert_eq!(graph.modules["b+"].version, "2");
        assert_eq!(graph.modules["c+"].version, "2");
        assert_eq!(graph.modules["c+"].mapping["d"], "d+");
        assert_eq!(graph.modules.len(), 4);
        // self + ordinary a + the built-in bazel_tools only
        assert_eq!(graph.root_mapping.len(), 3);
    }

    #[test]
    fn final_walk_prunes_nodep_only_modules_and_their_ordinary_dependencies() {
        // Selection.java:329-333, extended with a transitive dependency of e.
        let f = Fixture::new("bazel_dep(name='a',version='1')\nbazel_dep(name='b',version='1')");
        f.module("a", "1", "bazel_dep(name='d',version='1')");
        f.module("b", "1", "bazel_dep(name='d',version='2')");
        f.module("d", "1", "bazel_dep(name='e',version='1')");
        f.module("d", "2", "bazel_dep(name='e',version='1',repo_name=None)");
        f.module("e", "1", "bazel_dep(name='f',version='1')");
        f.module("f", "1", "");
        let graph = f.resolve();
        assert_eq!(graph.modules["d+"].version, "2");
        assert!(!graph.modules.contains_key("e+"));
        assert!(!graph.modules.contains_key("f+"));
        assert!(!graph.modules["d+"].mapping.contains_key("e"));
        assert_eq!(graph.modules.len(), 3);
        assert_eq!(graph.modules["d+"].module.dependencies.len(), 1);
    }

    #[test]
    fn nodep_root_cycles_and_development_filtering_use_ordinary_dependency_rules() {
        let f = Fixture::new(
            "module(name='root')\nbazel_dep(name='a',version='1')\nbazel_dep(name='a',version='2',repo_name=None,dev_dependency=True)",
        );
        f.module("a", "1", "bazel_dep(name='root',version='999',repo_name=None)\nbazel_dep(name='a',version='777',repo_name=None,dev_dependency=True)");
        f.module("a", "2", "");
        assert_eq!(f.resolve().modules["a+"].version, "2");
        let mut options = f.options();
        options.ignore_dev_dependencies = true;
        let graph = resolve(&f.root, &options).unwrap();
        assert_eq!(graph.modules["a+"].version, "1");
        assert!(!graph.modules["a+"].mapping.contains_key("root"));
        assert_eq!(graph.modules.len(), 1);
    }

    #[test]
    fn multiple_override_requires_all_allowed_versions_in_discovery_not_just_on_disk() {
        let f = Fixture::new(
            "bazel_dep(name='c',version='1')\nmultiple_version_override(module_name='c',versions=['1','2'])",
        );
        f.module("c", "1", "");
        // Existence in the registry is insufficient: the override must not load
        // or inject allowed versions. A malformed file makes this observable.
        f.raw_module("c", "2", "module(");
        f.fails("does not exist in the discovered dependency graph");
        std::fs::write(
            f.root.join("MODULE.bazel"),
            "multiple_version_override(module_name='c',versions=['1'])",
        )
        .unwrap();
        f.fails("at least 2 versions");
    }

    #[test]
    fn multiple_override_snaps_up_to_nearest_allowed_version_and_maps_each_version() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nbazel_dep(name='b',version='1')\nmultiple_version_override(module_name='c',versions=['3','2'])",
        );
        f.module("a", "1", "bazel_dep(name='c',version='1')");
        f.module("b", "1", "bazel_dep(name='c',version='2',repo_name='low')\nbazel_dep(name='c',version='3',repo_name='high')");
        for version in ["1", "2", "3"] {
            f.module("c", version, "");
        }
        f.module("c", "1", "bazel_dep(name='old',version='1')");
        f.module("c", "2", "bazel_dep(name='new',version='1')");
        f.module("old", "1", "");
        f.module("new", "1", "");
        let graph = f.resolve();
        assert!(!graph.modules.contains_key("c+"));
        assert!(!graph.modules.contains_key("c+1"));
        assert_eq!(graph.modules["c+2"].version, "2");
        assert_eq!(graph.modules["c+3"].version, "3");
        assert_eq!(graph.modules["a+"].mapping["c"], "c+2");
        assert_eq!(graph.modules["b+"].mapping["low"], "c+2");
        assert_eq!(graph.modules["b+"].mapping["high"], "c+3");
        assert_eq!(graph.modules["c+2"].mapping["c"], "c+2");
        assert_eq!(graph.modules["c+3"].mapping.get(""), None);
        assert!(!graph.modules.contains_key("old+"));
        assert_eq!(graph.modules["c+2"].mapping["new"], "new+");
        assert!(
            matches!(&graph.modules["c+2"].source, ModuleSource::Registry { version, .. } if version == "2")
        );
    }

    #[test]
    fn canonical_version_suffix_depends_on_final_ordinary_reachability_not_nodeps() {
        let f = Fixture::new(
            "bazel_dep(name='c',version='1')\nbazel_dep(name='c',version='2',repo_name=None)\nmultiple_version_override(module_name='c',versions=['1','2'])",
        );
        f.module("c", "1", "");
        f.module("c", "2", "");
        let graph = f.resolve();
        assert_eq!(graph.modules.len(), 1);
        assert_eq!(graph.modules["c+"].version, "1");
        assert_eq!(graph.root_mapping["c"], "c+");
        assert_eq!(graph.modules["c+"].mapping["c"], "c+");
        std::fs::write(f.root.join("MODULE.bazel"), "bazel_dep(name='c',version='1',repo_name='low')\nbazel_dep(name='c',version='2',repo_name='high')\nmultiple_version_override(module_name='c',versions=['1','2'])").unwrap();
        let graph = f.resolve();
        assert_eq!(graph.modules.len(), 2);
        assert_eq!(graph.root_mapping["low"], "c+1");
        assert_eq!(graph.root_mapping["high"], "c+2");
    }

    #[test]
    fn above_ceiling_versions_fail_only_when_reachable_after_rewriting() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nbazel_dep(name='b',version='1')\nbazel_dep(name='c',version='1',repo_name='low')\nbazel_dep(name='c',version='2',repo_name='high')\nmultiple_version_override(module_name='c',versions=['1','2'])",
        );
        f.module("a", "1", "bazel_dep(name='c',version='9')");
        f.module("a", "2", "");
        f.module("b", "1", "bazel_dep(name='a',version='2')");
        for version in ["1", "2", "9"] {
            f.module("c", version, "");
        }
        let graph = f.resolve();
        assert_eq!(graph.modules["a+"].version, "2");
        assert!(!graph.modules.contains_key("c+9"));
        assert_eq!(graph.root_mapping["low"], "c+1");
        // Now the selected a@2 also requires the invalid above-ceiling group.
        f.module("a", "2", "bazel_dep(name='c',version='9')");
        f.fails("not allowed by the multiple_version_override");
    }

    #[test]
    fn above_ceiling_nodep_must_validate_before_nodep_only_pruning() {
        let f = Fixture::new(
            "bazel_dep(name='c',version='1')\nbazel_dep(name='c',version='2',repo_name=None)\nbazel_dep(name='c',version='9',repo_name=None)\nmultiple_version_override(module_name='c',versions=['1','2'])",
        );
        for version in ["1", "2", "9"] {
            f.module("c", version, "");
        }
        // c@9 would disappear from a normal-edge-only graph, but the stricter
        // first walk must still reject its fulfilled nodep edge.
        f.fails("not allowed by the multiple_version_override");
    }

    #[test]
    fn duplicate_aliases_after_multiple_override_snapping_are_rejected() {
        let f = Fixture::new(
            "bazel_dep(name='c',version='1',repo_name='first')\nbazel_dep(name='c',version='2',repo_name='second')\nbazel_dep(name='c',version='3',repo_name='third')\nmultiple_version_override(module_name='c',versions=['2','3'])",
        );
        for version in ["1", "2", "3"] {
            f.module("c", version, "");
        }
        f.fails("duplicate resolved dependency");
    }

    #[test]
    fn nodep_only_module_duplicate_dependencies_are_validated_before_pruning() {
        let f = Fixture::new(
            "bazel_dep(name='c',version='1')\nbazel_dep(name='c',version='2',repo_name=None)\nmultiple_version_override(module_name='c',versions=['1','2'])",
        );
        f.module("c", "1", "");
        f.module("c", "2", "bazel_dep(name='z',version='1',repo_name='first')\nbazel_dep(name='z',version='2',repo_name='second')");
        f.module("z", "1", "");
        f.module("z", "2", "");
        // c@2 and z are eventually nodep-only, but c@2's duplicate ordinary
        // aliases make the intermediate validated graph illegal.
        f.fails("duplicate resolved dependency");
    }

    #[test]
    fn multiple_override_deduplicates_normalized_allowed_versions_and_honors_registry() {
        let f = Fixture::new("");
        f.module("c", "1", "");
        std::fs::write(f.root.join("MODULE.bazel"), format!("bazel_dep(name='c',version='1+request')\nmultiple_version_override(module_name='c',versions=['1+one','1+two'],registry={:?})", format!("file://{}", f.registry.display()))).unwrap();
        // Two entries are required, not two distinct normalized versions.
        let graph = resolve(&f.root, &ResolverOptions::default()).unwrap();
        assert_eq!(graph.modules.len(), 1);
        assert_eq!(graph.modules["c+"].version, "1");
        assert!(
            matches!(&graph.modules["c+"].source, ModuleSource::Registry { registry, version, .. } if registry.local_path() == Some(f.registry.as_path()) && version == "1")
        );
    }

    #[test]
    fn well_known_platforms_repo_keeps_its_official_canonical_name() {
        let f = Fixture::new("bazel_dep(name='platforms',version='1',repo_name='constraints')");
        f.module("platforms", "1", "");
        let graph = f.resolve();
        assert_eq!(graph.modules["platforms"].canonical_name, "platforms");
        assert_eq!(graph.root_mapping["constraints"], "platforms");
        assert_eq!(graph.modules["platforms"].mapping["platforms"], "platforms");
    }

    #[test]
    fn duplicate_root_overrides_are_ignored_only_in_ignore_dev_context() {
        let f = Fixture::new(
            "bazel_dep(name='a',version='1')\nlocal_path_override(module_name='a',path='unused-one')\nlocal_path_override(module_name='a',path='unused-two')",
        );
        f.module("a", "1", "");
        f.fails("duplicate override");
        assert!(
            bzlmod::evaluate(&f.root.join("MODULE.bazel"))
                .unwrap_err()
                .contains("duplicate override")
        );
        let mut options = f.options();
        options.ignore_dev_dependencies = true;
        let graph = resolve(&f.root, &options).unwrap();
        assert!(graph.root.overrides.is_empty());
        assert_eq!(graph.modules["a+"].version, "1");
        assert!(matches!(
            graph.modules["a+"].source,
            ModuleSource::Registry { .. }
        ));
    }

    #[test]
    fn only_root_exposes_empty_apparent_repository_name() {
        let f = Fixture::new("module(name='root')\nbazel_dep(name='a',version='1')");
        f.raw_module("a", "1", "module(name='a',version='1',repo_name='self_alias')\nbazel_dep(name='root',version='999',repo_name='back')");
        let graph = f.resolve();
        assert_eq!(graph.root_mapping.get("").map(String::as_str), Some(""));
        let mapping = &graph.modules["a+"].mapping;
        assert_eq!(mapping.get(""), None);
        assert_eq!(mapping.get("self_alias").map(String::as_str), Some("a+"));
        assert_eq!(mapping.get("back").map(String::as_str), Some(""));
    }

    #[test]
    fn duplicate_nonroot_overrides_are_ignored_for_registry_and_local_modules() {
        let f = Fixture::new("bazel_dep(name='a',version='1')");
        let declarations = "local_path_override(module_name='unused',path='first')\nlocal_path_override(module_name='unused',path='second')";
        f.module("a", "1", declarations);
        let graph = f.resolve();
        assert!(graph.modules["a+"].module.overrides.is_empty());
        assert_eq!(graph.modules.len(), 1);
        f.local("local-a", &format!("module(name='a')\n{declarations}"));
        std::fs::write(
            f.root.join("MODULE.bazel"),
            "bazel_dep(name='a')\nlocal_path_override(module_name='a',path='local-a')",
        )
        .unwrap();
        let graph = f.resolve();
        assert!(graph.modules["a+"].module.overrides.is_empty());
        assert!(matches!(
            graph.modules["a+"].source,
            ModuleSource::LocalPath(_)
        ));
    }

    #[test]
    fn blank_metadata_and_null_yanked_versions_are_empty_but_bad_shapes_fail() {
        let f = Fixture::new("bazel_dep(name='a',version='1')");
        f.module("a", "1", "");
        for text in ["", " \t\n\r ", "{}", r#"{"yanked_versions":null}"#] {
            f.metadata("a", text);
            assert_eq!(f.resolve().modules["a+"].version, "1");
        }
        for (text, expected) in [
            ("{", "invalid registry metadata"),
            ("[]", "registry metadata must be an object"),
            ("null", "registry metadata must be an object"),
            (
                r#"{"yanked_versions":[]}"#,
                "yanked_versions must be an object",
            ),
            (
                r#"{"yanked_versions":{"1":null}}"#,
                "reason must be a string",
            ),
        ] {
            f.metadata("a", text);
            f.fails(expected);
        }
    }

    #[test]
    fn missing_registry_root_falls_back_but_non_directory_registry_is_an_error() {
        let f = Fixture::new("bazel_dep(name='a',version='1')");
        f.module("a", "1", "");
        let missing = f.base.join("does-not-exist").join("registry");
        let options = ResolverOptions {
            registries: vec![missing.clone().into(), f.registry.clone().into()],
            ..Default::default()
        };
        assert!(!missing.exists());
        assert_eq!(
            resolve(&f.root, &options).unwrap().modules["a+"].version,
            "1"
        );
        let file = f.base.join("not-a-directory");
        std::fs::write(&file, "registry cannot be a file").unwrap();
        let options = ResolverOptions {
            registries: vec![file.into(), f.registry.clone().into()],
            ..Default::default()
        };
        assert!(
            resolve(&f.root, &options)
                .unwrap_err()
                .contains("not a directory")
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_first_registry_is_not_hidden_by_a_valid_fallback() {
        let f = Fixture::new("bazel_dep(name='a',version='1')");
        f.module("a", "1", "");
        let link = f.base.join("linked-registry");
        std::os::unix::fs::symlink(&f.registry, &link).unwrap();
        let options = ResolverOptions {
            registries: vec![link.into(), f.registry.clone().into()],
            ..Default::default()
        };
        assert!(
            resolve(&f.root, &options)
                .unwrap_err()
                .contains("symlink registry paths")
        );
    }

    #[cfg(unix)]
    #[test]
    fn permission_denied_registry_is_not_hidden_by_a_valid_fallback() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new("bazel_dep(name='a',version='1')");
        f.module("a", "1", "");
        let denied = f.base.join("denied-registry");
        std::fs::create_dir(&denied).unwrap();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o0)).unwrap();
        let probe = std::fs::read_dir(&denied);
        let options = ResolverOptions {
            registries: vec![denied.clone().into(), f.registry.clone().into()],
            ..Default::default()
        };
        let result = resolve(&f.root, &options);
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Privileged test runners can bypass Unix permissions; assert the error
        // on every runner where the OS actually denies access to this fixture.
        if let Err(error) = probe {
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(result.unwrap_err().contains("Permission denied"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn registry_symlink_components_and_metadata_are_rejected() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new("bazel_dep(name='a',version='1')");
        let outside = f.local("outside", "module(name='a',version='1')");
        let parent = f.registry.join("modules/a");
        std::fs::create_dir_all(&parent).unwrap();
        symlink(&outside, parent.join("1")).unwrap();
        f.fails("symlink registry paths");
        std::fs::remove_file(parent.join("1")).unwrap();
        f.module("a", "1", "");
        std::fs::write(outside.join("metadata.json"), "{}").unwrap();
        symlink(outside.join("metadata.json"), parent.join("metadata.json")).unwrap();
        f.fails("symlink registry paths");
    }
}
