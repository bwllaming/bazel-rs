//! The evaluator as a [`Host`]: a phase-1 body's view of one node
//! attempt. Reads go to [`EvalShared`] or to the values of needed nodes
//! ([`Cx::need`]); what the walk writes to the engine becomes the node's
//! value (`Ct1Ok`, memo values) or a transcript event ([`Event`]); the
//! S1 coordinator services (package loading, target lookups, aspect
//! definitions: Pkg/Tgt nodes in S2) go through [`Phase1Cx::engine`].
//!
//! Owner: worker B.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::config_registry::ExecPlatform;
use crate::configuration::{ConfigId, Configuration};
use crate::label::{Label, PackageId};
use crate::package::{Rule, RuleKind};
use crate::package_specification::GroupNode;
use crate::platforms::PlatformInfo;
use crate::repository::RepositorySet;
use crate::toolchains::{RegisteredToolchains, ToolchainContextKey, UnloadedToolchainContext};
use crate::visibility::Visibility;

use super::super::super::{
    AspectToolchains, ConfiguredNode, ConfiguredTargetKey, ExecutionPlatforms, PlatformError,
    Registration, ResolutionError, RunUnderEdge, Target, TransitionCacheKey,
    TransitionConfigurations, TransitionDetails, check_macro_namespace, cquery,
    uses_toolchain_resolution,
};
use super::super::cquery_ops::CqueryOp;
use super::super::cx::Missing;
use super::super::key::{CtKey, NodeKey, Observes};
use super::super::linearize::chains;
use super::super::linearize::driver::Published;
use super::super::shared::EvalShared;
use super::super::transcript::{CqueryEdge, Event, ToolchainImpl, Transcript};
use super::super::value::{Ct1Ok, Ct1Value, NodeValue, TransitionValue};
use super::bodies::Phase1Cx;
use super::host::Host;
use super::phase1::Phase1;

/// The error text a body returns when an attempt stops at a [`Missing`]
/// (the stashed reason wins over whatever the body made of the text).
const MISSING: &str = "\u{1}missing";

/// The accumulated `Ct1Ok` fields of a CT1 attempt.
#[derive(Default)]
struct Ct1Acc {
    node: Option<ConfiguredNode>,
    rule: Option<Arc<Rule>>,
    delegate: Option<ConfiguredTargetKey>,
    toolchain_context: Option<Arc<UnloadedToolchainContext>>,
    exec_groups: Option<crate::exec_groups::TargetExecGroups>,
    exec_config: Option<ConfigId>,
    group_exec_configs: BTreeMap<String, ConfigId>,
    edge_configs: Option<BTreeMap<String, TransitionConfigurations>>,
    deferred_duplicates: Option<Vec<String>>,
    empty_configuration: bool,
    planned: bool,
}

/// One attempt of a phase-1 node body.
pub(crate) struct EvalHost<'c, 'e> {
    shared: &'c EvalShared,
    cx: &'c mut dyn Phase1Cx<'e>,
    /// The CT1 key being analyzed (CT1 and Src bodies).
    own: Option<CtKey>,
    /// Inside a platform's tree (the empty configuration).
    platform_tree: bool,
    acc: Ct1Acc,
    /// The CT1 values this attempt needed, by ConfiguredTargetKey (the
    /// variant it reached: its reads of a dependency's value).
    reached: crate::fast_hash::FxHashMap<ConfiguredTargetKey, (CtKey, Arc<Ct1Value>)>,
    /// The toolchain implementations this attempt claimed (the forced
    /// execution platform of its edge to each; pass 1 decides the first
    /// claim in DFS order, a conflict with another body's).
    claimed: BTreeMap<ConfiguredTargetKey, Label>,
    /// A copy of the CT1 transcript (the value carries it).
    events: Vec<Event>,
    missing: Option<Missing>,
    resolving_aspect_toolchains: bool,
    /// The node starts a fresh active chain (a platform, the registered
    /// toolchains or execution platforms).
    fresh_chain: bool,
    /// The registration cycle reports a dependency's failure carried
    /// (rendered here: `take_*_cycle_report`), `true` for toolchains.
    cycle_reports: Vec<(bool, String)>,
    /// The packages whose Pkg node this attempt used already (one
    /// `MemoUse` each: pass 1 replays a memo at its first use).
    used_packages: crate::fast_hash::FxHashSet<PackageId>,
    /// The CT1 keys this attempt hinted (on the pool).
    hinted: Vec<NodeKey>,
    /// The registered toolchains' configuration while this attempt
    /// expands their patterns (the RegToolchains body): each registered
    /// toolchain is hinted as soon as the expansion finds it
    /// (`RegistrationHost::found`).
    registration_hints: Option<ConfigId>,
}

impl<'c, 'e> EvalHost<'c, 'e> {
    pub(crate) fn new(
        shared: &'c EvalShared,
        cx: &'c mut dyn Phase1Cx<'e>,
        own: Option<CtKey>,
        platform_tree: bool,
    ) -> Self {
        Self {
            shared,
            cx,
            own,
            platform_tree,
            acc: Ct1Acc::default(),
            reached: Default::default(),
            claimed: BTreeMap::new(),
            events: Vec::new(),
            missing: None,
            resolving_aspect_toolchains: false,
            fresh_chain: false,
            cycle_reports: Vec::new(),
            used_packages: Default::default(),
            hinted: Vec::new(),
            registration_hints: None,
        }
    }

    /// The `MemoUse` of `package`'s Pkg node (its commit's effects at the
    /// first linearized use; nothing for a package loaded before phase 1).
    fn use_package(&mut self, package: &PackageId) {
        if self.shared.loading.preloaded.contains_key(package)
            || !self.used_packages.insert(package.clone())
        {
            return;
        }
        self.memo_use(&NodeKey::Pkg(package.clone()));
    }

    /// A loaded package (the walk's `load_package` + `packages[id]`).
    fn package(&mut self, package: &PackageId) -> Result<Arc<super::loading::PkgValue>, String> {
        self.use_package(package);
        match self.need(NodeKey::Pkg(package.clone())) {
            Ok(value) => super::loading::pkg_of(value.as_ref()),
            Err(missing) => Err(self.stop(missing)),
        }
    }

    fn emit(&mut self, event: Event) {
        // The value's copy of the transcript, unless the coordinator keeps
        // it (BAZEL_RS_ANALYSIS=eval).
        if self.own.is_some() && !self.cx.flags().linearized {
            self.events.push(event.clone());
        }
        self.cx.emit(event);
    }

    /// `need` with the attempt's missing reason stashed.
    fn need(&mut self, key: NodeKey) -> Result<Arc<NodeValue>, Missing> {
        self.cx.need_one(key)
    }

    /// The variant of `key` this attempt reached (its plain key else).
    fn reached_variant(&self, key: &ConfiguredTargetKey) -> CtKey {
        self.reached
            .get(key)
            .map(|(ct, _)| ct.clone())
            .unwrap_or_else(|| CtKey::plain(key.clone()))
    }

    fn stop(&mut self, missing: Missing) -> String {
        let missing = match missing {
            // On the pool, the attempt waits for every edge it hinted
            // (one restart, not one per edge another worker runs).
            Missing::Nodes(mut ids) if !self.hinted.is_empty() => {
                let mut seen: crate::fast_hash::FxHashSet<super::super::key::NodeId> =
                    ids.iter().copied().collect();
                for hinted in std::mem::take(&mut self.hinted) {
                    let id = self.cx.id_of(&hinted);
                    if seen.insert(id) {
                        ids.push(id);
                    }
                }
                Missing::Nodes(ids)
            }
            missing => missing,
        };
        self.missing.get_or_insert(missing);
        MISSING.to_owned()
    }

    /// Attempts run on the pool now (S2).
    fn pooled(&self) -> bool {
        self.shared.loading.pooled_here()
    }

    /// Stop: only the sequential pass runs this attempt (a flush; S2).
    fn inline(&mut self) -> String {
        self.cx.missing_here();
        self.stop(Missing::Repo(super::bodies::INLINE.to_owned()))
    }

    /// Schedule `deps` on the pool ahead (their `Tgt` lookups, or their
    /// CT1 keys when the rule is known); the CT1 keys hinted.
    fn hint_keys(&mut self, deps: &[(Label, ConfigId)]) -> Vec<NodeKey> {
        // On the pool, or in the sequential pass while the pool serves
        // (its context schedules them; otherwise it ignores hints).
        if deps.is_empty() || !(self.pooled() || self.shared.loading.serving()) {
            return Vec::new();
        }
        let mut keys = Vec::new();
        let mut rules = Vec::new();
        for (label, config) in deps {
            let rule = match self.cx.peek(&NodeKey::Tgt(label.clone())) {
                Some(value) => match value.as_ref() {
                    NodeValue::Tgt(Ok(Target::Rule(rule) | Target::Output(rule, _)), _) => {
                        Some(Arc::clone(rule))
                    }
                    _ => None,
                },
                None => match self.cx.peek(&NodeKey::Pkg(label.package_id())) {
                    Some(value) => super::loading::pkg_of(&value)
                        .ok()
                        .and_then(|pkg| pkg.rule_of(label)),
                    None => {
                        keys.push(NodeKey::Tgt(label.clone()));
                        None
                    }
                },
            };
            if let Some(rule) = rule {
                rules.push((rule, *config));
            }
        }
        let mut no_config: Vec<(ConfigId, bool)> = Vec::new();
        for (_, config) in &rules {
            if !no_config.iter().any(|(known, _)| known == config) {
                no_config.push((*config, self.configuration(*config).native.no_config));
            }
        }
        let platform_tree = self.platform_tree;
        let hinted: Vec<NodeKey> = rules
            .iter()
            .map(|(rule, config)| {
                let no_config = no_config
                    .iter()
                    .find(|(known, _)| known == config)
                    .is_some_and(|(_, no_config)| *no_config);
                let key = ConfiguredTargetKey::new(rule.label.clone(), *config);
                let forced_exec = self.forced_exec(&key);
                NodeKey::Ct1(edge_ct_key(
                    no_config,
                    rule,
                    key,
                    platform_tree,
                    forced_exec,
                ))
            })
            .collect();
        keys.extend(hinted.iter().cloned());
        self.cx.hint(&keys);
        hinted
    }

    fn memo_use(&mut self, key: &NodeKey) {
        let id = self.cx.id_of(key);
        self.emit(Event::MemoUse(id));
    }

    fn own_key(&self) -> Option<&ConfiguredTargetKey> {
        self.own.as_ref().map(|own| &own.key)
    }

    /// The done CT1 value of `key` (the walk's `configured` lookup: absent
    /// when not analyzed or failed): the variant this attempt reached,
    /// else the first one done (a key the attempt reads without reaching
    /// it: an alias's actual target).
    fn ct1_value(&self, key: &ConfiguredTargetKey) -> Option<Arc<super::super::value::Ct1Value>> {
        if let Some((_, value)) = self.reached.get(key) {
            return Some(Arc::clone(value));
        }
        self.cx.ct1_done(key)
    }

    fn ct1_ok<T>(&self, key: &ConfiguredTargetKey, read: impl FnOnce(&Ct1Ok) -> T) -> Option<T> {
        let value = self.ct1_value(key)?;
        value.outcome.as_ref().ok().map(read)
    }

    /// The CtKey of an edge to `rule` in `config` from this attempt: this
    /// context's variant (inside a platform's tree or not, forced to the
    /// execution platform this attempt claimed it for). Which variant is
    /// the configured target is pass 1's decision (the first reached in
    /// DFS order; a consumer of another variant must observe the same
    /// value: its context-divergence check).
    fn edge_key(&mut self, rule: &Rule, key: ConfiguredTargetKey) -> CtKey {
        let no_config = self.configuration(key.config).native.no_config;
        let forced_exec = self.claimed.get(&key).cloned();
        edge_ct_key(no_config, rule, key, self.platform_tree, forced_exec)
    }

    /// Need the CT1 node of `rule`'s key (a dependency edge): its outcome.
    fn need_ct1(
        &mut self,
        rule: &Arc<Rule>,
        key: ConfiguredTargetKey,
        reach: bool,
    ) -> Result<(), String> {
        let ct = self.edge_key(rule, key.clone());
        let node = NodeKey::Ct1(ct.clone());
        let id = self.cx.id_of(&node);
        if reach {
            self.emit(Event::Reach(id));
        }
        let done = self.cx.ct1_done(&key).is_some();
        if !done {
            // The walk's active chain checks (Engine::analyze_key_body).
            let active = super::bodies::active_ct1();
            if active.contains(&key) {
                return Err(self.open_cycle_error(rule, &key));
            }
            if active.len() >= 256 {
                return Err("native prototype dependency depth limit (256) exceeded".into());
            }
        }
        match self.need(node) {
            Ok(value) => match value.as_ref() {
                NodeValue::Ct1(value) => match &value.outcome {
                    Ok(_) => {
                        self.reached.insert(key, (ct, Arc::clone(value)));
                        Ok(())
                    }
                    Err(error) => Err(self.chain_error(error.clone())),
                },
                _ => Err("internal error: a CT1 key with another value".to_owned()),
            },
            // The key is active (the pool: pass 1's cycle handler answered
            // the walk-order back edge).
            Err(Missing::BackEdge(_)) => Err(self.open_cycle_error(rule, &key)),
            Err(missing) => Err(self.stop(missing)),
        }
    }

    /// The walk's `cycle_error` for a reach of the active `key` (`rule`):
    /// the message is built bottom-up (linearize::chains): this body and
    /// the ones above it add themselves as it propagates.
    fn open_cycle_error(&self, rule: &Rule, key: &ConfiguredTargetKey) -> String {
        let self_edge = self.own_key() == Some(key);
        super::super::super::located(
            rule.location.as_deref(),
            crate::rule_errors::RuleEvents {
                rule_class: rule.rule_class_name(),
                label: &crate::rule_declarations::canonical_form(&rule.label),
            }
            .rule_message(&chains::open_cycle(key, self_edge)),
        )
    }

    /// A dependency's failure as this attempt receives it: a node starting
    /// a fresh chain (a platform's resolution, a registration) renders the
    /// chain errors (the walk's chain starts there) and keeps the
    /// registration reports for `take_*_cycle_report`.
    fn chain_error(&mut self, error: String) -> String {
        if !self.fresh_chain || !chains::is_open(&error) {
            return error;
        }
        let (text, reports) = chains::close(&error, None);
        self.cycle_reports.extend(reports);
        text
    }

    /// Run the CT1 body for `key` (the evaluator's `analyze_key_body`
    /// after the memo): the loaded rule's gates, then
    /// [`Phase1::analyze_rule`].
    fn ct1(&mut self, key: ConfiguredTargetKey) -> Result<(), String> {
        // The reacher looked the label up (its `Access`); the walk's body
        // does not look it up again (not even the engine's own lookup of a
        // reached output file's rule).
        let paused = crate::engine::eval::linearize::capture::pause(true);
        let needed = self.need(NodeKey::Tgt(key.label.clone()));
        crate::engine::eval::linearize::capture::pause(paused);
        let looked_up = match needed {
            Ok(value) => match value.as_ref() {
                value @ NodeValue::Tgt(..) => value.tgt(),
                _ => Err("internal error: a Tgt key with another value".to_owned()),
            },
            Err(missing) => Err(self.stop(missing)),
        };
        let rule = match looked_up? {
            Target::Rule(rule) | Target::Output(rule, _) => rule,
            Target::Source(_) => {
                return Err(format!(
                    "internal error: CT1 node of the source file {}",
                    key.label
                ));
            }
        };
        self.rule_gates(&rule)?;
        // The rule as loaded, for a delegation (whose plan entry is the
        // owner's).
        self.acc.rule = Some(Arc::clone(&rule));
        self.analyze_rule(rule, key, None)
    }

    fn finish_ct1(mut self, result: Result<(), String>) -> Result<NodeValue, Missing> {
        if let Some(missing) = self.missing.take() {
            return Err(missing);
        }
        let outcome = match result {
            Err(error) => {
                // This configured target joins the chain of a chain error
                // (linearize::chains).
                let error = match &self.own {
                    Some(own) => chains::on_ct1_failure(error, &own.key),
                    None => error,
                };
                self.events.push(Event::Error(error.as_str().into()));
                self.cx.emit(Event::Error(error.as_str().into()));
                Err(error)
            }
            Ok(()) => {
                let acc = std::mem::take(&mut self.acc);
                match (acc.node, acc.rule) {
                    (Some(node), Some(rule)) => Ok(Ct1Ok {
                        node: node.into_shared(),
                        rule,
                        delegate: acc.delegate,
                        toolchain_context: acc.toolchain_context,
                        exec_groups: acc.exec_groups,
                        exec_config: acc.exec_config,
                        group_exec_configs: acc.group_exec_configs,
                        edge_configs: acc.edge_configs,
                        deferred_duplicates: acc.deferred_duplicates,
                        empty_configuration: acc.empty_configuration,
                        aspect_attribute_configs: BTreeMap::new(),
                        conditions: Vec::new(),
                    }),
                    _ => Err("internal error: a CT1 body published no configured node".to_owned()),
                }
            }
        };
        Ok(NodeValue::Ct1(Arc::new(Ct1Value {
            outcome,
            transcript: Transcript {
                events: std::mem::take(&mut self.events),
            },
        })))
    }

    /// The last registration cycle report (`toolchains` or the execution
    /// platforms') a dependency's failure carried.
    fn take_cycle_report(&mut self, toolchains: bool) -> Option<String> {
        let at = self
            .cycle_reports
            .iter()
            .rposition(|(kind, _)| *kind == toolchains)?;
        Some(self.cycle_reports.remove(at).1)
    }

    /// A first-visit memo's computation begins (its scope, by a digest of
    /// the memo's key).
    fn memo_begin(&mut self, memo: &impl std::fmt::Debug) {
        self.emit(Event::MemoBegin(digest(memo)));
    }

    /// The memo's computation ended with `value` (its digest: pass 1
    /// compares a later use's with the first's).
    fn memo_end(&mut self, value: &impl std::fmt::Debug) {
        self.emit(Event::MemoEnd(digest(value)));
    }

    /// A memo value the engine keeps (phase 2 reads it; equal values for
    /// equal keys: first one wins).
    fn publish(&mut self, published: Published) {
        self.cx.defer(Box::new(move |coord| {
            if coord.lin.is_some() {
                coord.store.published.push(published);
            }
        }));
    }

    fn finish<T>(self, result: T) -> Result<T, Missing> {
        match self.missing {
            Some(missing) => Err(missing),
            None => Ok(result),
        }
    }
}

impl Host for EvalHost<'_, '_> {
    fn repositories(&self) -> &Arc<RepositorySet> {
        &self.shared.repositories
    }

    fn stopped(&self) -> bool {
        self.missing.is_some()
    }

    fn configuration(&self, config: ConfigId) -> Arc<Configuration> {
        Arc::clone(self.shared.configurations.lock().unwrap().get(config))
    }

    fn top_configuration(&self) -> Arc<Configuration> {
        Arc::clone(
            self.shared
                .configurations
                .lock()
                .unwrap()
                .top_configuration(),
        )
    }

    fn raw_top_configuration(&self) -> Arc<Configuration> {
        Arc::clone(
            self.shared
                .configurations
                .lock()
                .unwrap()
                .raw_top_configuration(),
        )
    }

    fn configuration_mnemonic(&self, config: ConfigId) -> String {
        self.shared
            .configurations
            .lock()
            .unwrap()
            .mnemonic(config)
            .to_owned()
    }

    fn exec_baseline_of(
        &self,
        configuration: &Configuration,
        target_scoped: &BTreeSet<Label>,
    ) -> (Arc<Configuration>, Option<Label>) {
        self.shared
            .configurations
            .lock()
            .unwrap()
            .exec_baseline_of(configuration, target_scoped)
    }

    fn intern_with_baseline(
        &mut self,
        configuration: Configuration,
        baseline: &Configuration,
    ) -> Result<ConfigId, String> {
        self.shared
            .configurations
            .lock()
            .unwrap()
            .intern(configuration, baseline)
    }

    fn intern_derived(
        &mut self,
        configuration: Configuration,
        target_scoped: &BTreeSet<Label>,
    ) -> Result<ConfigId, String> {
        self.shared
            .configurations
            .lock()
            .unwrap()
            .intern_derived(configuration, target_scoped)
    }

    fn intern_no_config(&mut self) -> ConfigId {
        self.shared
            .configurations
            .lock()
            .unwrap()
            .intern_no_config()
    }

    fn cquery(&self) -> bool {
        self.shared.options.cquery
    }

    fn keep_going(&self) -> bool {
        self.shared.options.keep_going
    }

    fn cquery_capture(&mut self) -> Option<&mut cquery::Capture> {
        None
    }

    fn run_under(&self) -> Option<&RunUnderEdge> {
        self.shared.options.run_under.as_ref()
    }

    fn requested_trimmed_root(&self) -> Option<ConfiguredTargetKey> {
        // The evaluator renders the cycle at the requested target's
        // segment (linearize::chains::close).
        None
    }

    fn target(&mut self, label: &Label) -> Result<Target, String> {
        let key = NodeKey::Tgt(label.clone());
        if self.cx.flags().tracking {
            let id = self.cx.id_of(&key);
            self.emit(Event::Access(id));
        }
        self.use_package(&label.package_id());
        match self.need(key.clone()) {
            Ok(value) => match value.as_ref() {
                value @ NodeValue::Tgt(..) => value.tgt(),
                _ => Err("internal error: a Tgt key with another value".to_owned()),
            },
            Err(missing) => Err(self.stop(missing)),
        }
    }

    fn load_package(&mut self, package: &PackageId) -> Result<(), String> {
        self.package(package).map(|_| ())
    }

    fn source_visibility(&mut self, label: &Label) -> Visibility {
        match self.package(&label.package_id()) {
            Ok(pkg) => super::loading::source_visibility(&pkg, label),
            Err(_) => Visibility::default(),
        }
    }

    fn resolve_group(&mut self, label: &Label) -> Result<Arc<GroupNode>, String> {
        // The walk resolves a group once (`group_nodes`), inside the user.
        self.memo_use(&NodeKey::Group(label.clone()));
        match self.need(NodeKey::Group(label.clone())) {
            Ok(value) => match value.as_ref() {
                NodeValue::Group(result) => result.clone(),
                _ => Err("internal error: a Group key with another value".to_owned()),
            },
            Err(Missing::BackEdge(_)) => Err(format!("package group include cycle at {label}")),
            Err(missing) => Err(self.stop(missing)),
        }
    }

    fn package_args(&mut self, package: &PackageId) -> crate::package::PackageArgs {
        match self.package(package) {
            Ok(pkg) => pkg.package.args.clone(),
            Err(_) => Default::default(),
        }
    }

    fn implicit_tests(&mut self, suite: &Rule) -> Vec<Label> {
        match self.package(&suite.label.package_id()) {
            Ok(pkg) => super::super::super::implicit_tests_in(Some(&pkg.package), suite),
            Err(_) => super::super::super::implicit_tests_in(None, suite),
        }
    }

    fn expand_registration_patterns(
        &mut self,
        patterns: &[(String, String)],
        kind: Registration,
    ) -> Result<Vec<Label>, ResolutionError> {
        self.emit(Event::ScopeEnter(&"expand_registration_patterns"));
        let expanded = super::super::super::expand_registration_patterns_in(
            &mut RegistrationHost(self),
            patterns,
            kind,
        );
        self.emit(Event::ScopeExit);
        expanded
    }

    fn warm_toolchain_patterns(&mut self, patterns: &[(String, String)]) {
        self.shared.repositories.warm_registrations(patterns);
        // The packages the expansion loads one after another: on the pool
        // all at once (their repositories' lane blockers side by side).
        if self.registration_hints.is_some()
            && super::loading::lane_ahead_enabled()
            && (self.pooled() || self.shared.loading.serving())
        {
            // Their repositories (a `/...` pattern's too) prepared ahead.
            self.shared
                .repositories
                .prepare_registrations_ahead(patterns);
            let keys: Vec<NodeKey> = self
                .shared
                .repositories
                .registration_packages(patterns)
                .into_iter()
                .filter(|package| !self.shared.loading.preloaded.contains_key(package))
                .map(NodeKey::Pkg)
                .collect();
            if !keys.is_empty() {
                self.cx.hint(&keys);
            }
        }
    }

    fn module_execution_platforms(
        &mut self,
        resolve: bool,
    ) -> Result<Vec<(String, String)>, String> {
        self.emit(Event::ScopeEnter(&"module_execution_platforms"));
        let found = super::loading::module_execution_platforms(self.shared, resolve);
        self.emit(Event::ScopeExit);
        found
    }

    fn attribute_aspects(
        &mut self,
        rule: &Rule,
        identities: &[String],
    ) -> Result<Vec<Arc<crate::aspects::AspectDefinition>>, String> {
        let mut aspects = Vec::with_capacity(identities.len());
        for identity in identities {
            let (definition, prints) =
                super::loading::aspect_definition(self.shared, identity, true);
            if let Some(prints) = prints {
                self.emit(Event::LoadPrints(Box::new(prints)));
            }
            let definition =
                definition?.ok_or_else(|| format!("Aspect '{identity}' is unknown"))?;
            aspects.push(match definition.for_attribute_of(rule) {
                Some(parameterized) => Arc::new(parameterized),
                None => definition,
            });
        }
        Ok(aspects)
    }

    fn loaded_attribute_aspects(
        &mut self,
        rule: &Rule,
        identities: &[String],
    ) -> Vec<Arc<crate::aspects::AspectDefinition>> {
        let registry = self
            .shared
            .aspects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        identities
            .iter()
            .filter_map(|identity| registry.get(identity))
            .map(|definition| match definition.for_attribute_of(rule) {
                Some(parameterized) => Arc::new(parameterized),
                None => definition,
            })
            .collect()
    }

    fn analyze(&mut self, label: &Label, config: ConfigId) -> Result<(), String> {
        // The walk looks a source file up until its analysis succeeded
        // once (`analyzed_sources`: later visits only track it): the
        // lookup is a memo scope (S2: first-visit state is pass 1's).
        let tracking = self.cx.flags().tracking;
        if tracking {
            self.memo_begin(&("source lookup", label));
        }
        let looked_up = self.target(label);
        let rule = match looked_up {
            Err(error) => {
                if tracking {
                    self.memo_failed();
                }
                return Err(error);
            }
            Ok(Target::Source(_)) => {
                // The visibility check runs once (`analyzed_sources`),
                // inside the first user.
                let source = NodeKey::Src(label.clone());
                let result = match self.need(source.clone()) {
                    Ok(value) => match value.as_ref() {
                        NodeValue::Src(result) => result.clone(),
                        _ => Err("internal error: a Src key with another value".to_owned()),
                    },
                    Err(missing) => Err(self.stop(missing)),
                };
                if tracking {
                    match result {
                        Ok(()) => self.memo_end(&()),
                        Err(_) => self.memo_failed(),
                    }
                    self.emit(Event::Source(label.clone()));
                }
                self.memo_use(&source);
                return result;
            }
            Ok(Target::Rule(rule)) => {
                if tracking {
                    self.memo_failed();
                }
                rule
            }
            Ok(Target::Output(rule, _)) => {
                if tracking {
                    self.memo_failed();
                }
                check_macro_namespace(&rule, label)?;
                rule
            }
        };
        let key = ConfiguredTargetKey::new(rule.label.clone(), config);
        self.need_ct1(&rule, key, true)
    }

    fn analyze_key(
        &mut self,
        label: &Label,
        config: ConfigId,
        apply_rule_transition: bool,
        exec_platform: Option<ExecPlatform>,
    ) -> Result<(), String> {
        let rule = match self.target(label)? {
            Target::Rule(rule) | Target::Output(rule, _) => rule,
            Target::Source(_) => return self.analyze(label, config),
        };
        let key = ConfiguredTargetKey {
            label: rule.label.clone(),
            config,
            apply_rule_transition,
            exec_platform,
        };
        self.need_ct1(&rule, key, true)
    }

    fn analyze_detached(&mut self, label: &Label, config: ConfigId) -> Result<(), String> {
        Host::analyze(self, label, config)
    }

    fn configured_node(&mut self, key: &ConfiguredTargetKey) -> Option<ConfiguredNode> {
        if self.own_key() == Some(key) {
            return self.acc.node.clone();
        }
        self.ct1_ok(key, |ok| (*ok.node).clone())
    }

    fn configured_rule(&mut self, key: &ConfiguredTargetKey) -> Option<Arc<Rule>> {
        if self.own_key() == Some(key) {
            return self.acc.rule.clone().filter(|_| self.acc.planned);
        }
        // `configured_rules`: custom rules and incompatible targets, never
        // a delegating key.
        self.ct1_ok(key, |ok| {
            ((ok.rule.custom.is_some() || ok.node.incompatible.is_some()) && ok.delegate.is_none())
                .then(|| Arc::clone(&ok.rule))
        })
        .flatten()
    }

    fn rule_delegation(&mut self, key: &ConfiguredTargetKey) -> Option<ConfiguredTargetKey> {
        if self.own_key() == Some(key) {
            return self.acc.delegate.clone();
        }
        self.ct1_ok(key, |ok| ok.delegate.clone()).flatten()
    }

    fn toolchain_context_of(
        &mut self,
        key: &ConfiguredTargetKey,
    ) -> Option<Arc<UnloadedToolchainContext>> {
        if self.own_key() == Some(key) {
            return self.acc.toolchain_context.clone();
        }
        self.ct1_ok(key, |ok| ok.toolchain_context.clone())
            .flatten()
    }

    fn exec_groups_of(
        &mut self,
        key: &ConfiguredTargetKey,
    ) -> Option<crate::exec_groups::TargetExecGroups> {
        if self.own_key() == Some(key) {
            return self.acc.exec_groups.clone();
        }
        self.ct1_ok(key, |ok| ok.exec_groups.clone()).flatten()
    }

    fn exec_config_of(&mut self, key: &ConfiguredTargetKey) -> Option<ConfigId> {
        if self.own_key() == Some(key) {
            return self.acc.exec_config;
        }
        self.ct1_ok(key, |ok| ok.exec_config).flatten()
    }

    fn group_exec_config_of(&mut self, key: &ConfiguredTargetKey, group: &str) -> Option<ConfigId> {
        if self.own_key() == Some(key) {
            return self.acc.group_exec_configs.get(group).copied();
        }
        self.ct1_ok(key, |ok| ok.group_exec_configs.get(group).copied())
            .flatten()
    }

    fn edge_configs_of(
        &mut self,
        key: &ConfiguredTargetKey,
        attribute: &str,
    ) -> Option<TransitionConfigurations> {
        if self.own_key() == Some(key) {
            return self
                .acc
                .edge_configs
                .as_ref()
                .and_then(|configs| configs.get(attribute).cloned());
        }
        self.ct1_ok(key, |ok| {
            ok.edge_configs
                .as_ref()
                .and_then(|configs| configs.get(attribute).cloned())
        })
        .flatten()
    }

    fn source_analyzed(&mut self, _label: &Label) -> bool {
        false
    }

    fn record_source_analyzed(&mut self, _label: &Label) {}

    fn configured_contains(&mut self, _key: &ConfiguredTargetKey) -> bool {
        false
    }

    fn record_keep_going_edge(&mut self, _key: &ConfiguredTargetKey) {}

    fn active_push(&mut self, _key: &ConfiguredTargetKey) {}

    fn active_pop(&mut self) {}

    fn active_position(&mut self, _key: &ConfiguredTargetKey) -> Option<usize> {
        None
    }

    fn active_len(&mut self) -> usize {
        0
    }

    fn active_keys(&mut self) -> Vec<ConfiguredTargetKey> {
        super::bodies::active_ct1()
    }

    fn ahead(&self) -> bool {
        false
    }

    fn ahead_abort(&mut self, what: &str) -> String {
        format!("internal error: ahead-of-turn {what} in the evaluator")
    }

    fn track_key(&mut self, _key: &ConfiguredTargetKey) -> Option<u32> {
        None
    }

    fn track_enter(&mut self, _tracked: Option<u32>) {}

    fn track_entry(&mut self, _tracked: Option<u32>, _plan_len: usize) {}

    fn track_position(&mut self, _tracked: Option<u32>, _plan_len: usize) {}

    fn track_source(&mut self, label: &Label) {
        if self.cx.flags().tracking {
            self.emit(Event::Source(label.clone()));
        }
    }

    // Phase-1 prefetch (crate::prefetch) is the walk's: the evaluator's
    // Pkg nodes load in parallel themselves.
    fn prefetch_rule(&mut self, _rule: &Rule) {}

    fn prefetch_note_condition(
        &mut self,
        _text: &str,
        _matching: &crate::configured_attributes::ConfigMatching,
    ) {
    }

    fn prefetch_platforms(&mut self, _target: &Arc<PlatformInfo>, _host: &Arc<PlatformInfo>) {}

    fn prefetch_resolved(&mut self, _resolved: &UnloadedToolchainContext) {}

    fn prefetch_compatible_toolchain(
        &mut self,
        _declared: &crate::toolchains::DeclaredToolchainInfo,
    ) {
    }

    fn hint_edges(&mut self, deps: &[(Label, ConfigId)]) {
        let hinted = self.hint_keys(deps);
        self.hinted.extend(hinted);
    }

    fn plan_len(&mut self) -> usize {
        0
    }

    fn plan_push(&mut self, key: ConfiguredTargetKey, rule: Arc<Rule>) {
        if let Some(own) = self.own.clone()
            && own.key == key
        {
            self.acc.rule = Some(rule);
            self.acc.planned = true;
            self.emit(Event::PlanPush);
        }
    }

    fn publish_node(&mut self, key: &ConfiguredTargetKey, node: ConfiguredNode) {
        self.acc.node = Some(node);
        // The walk's `configured.insert`: the key leaves the active chain
        // (pass 1's `Done`).
        if self.own_key() == Some(key) {
            self.emit(Event::Done);
        }
    }

    fn record_delegation(&mut self, _key: ConfiguredTargetKey, owner: ConfiguredTargetKey) {
        self.acc.delegate = Some(owner);
    }

    fn record_configured_rule(&mut self, _key: &ConfiguredTargetKey, rule: &Arc<Rule>) {
        self.acc.rule = Some(Arc::clone(rule));
    }

    fn record_empty_configuration(&mut self, _key: &ConfiguredTargetKey) {
        self.acc.empty_configuration = true;
    }

    fn record_exec_config(&mut self, _key: &ConfiguredTargetKey, config: ConfigId) {
        self.acc.exec_config = Some(config);
    }

    fn record_group_exec_config(
        &mut self,
        _key: &ConfiguredTargetKey,
        group: &str,
        config: ConfigId,
    ) {
        self.acc.group_exec_configs.insert(group.to_owned(), config);
    }

    fn record_edge_configs(
        &mut self,
        _key: &ConfiguredTargetKey,
        configs: BTreeMap<String, TransitionConfigurations>,
    ) {
        self.acc.edge_configs = Some(configs);
    }

    fn record_deferred_duplicates(&mut self, _key: &ConfiguredTargetKey, errors: Vec<String>) {
        self.acc.deferred_duplicates = Some(errors);
    }

    fn record_toolchain_context(
        &mut self,
        _key: &ConfiguredTargetKey,
        context: UnloadedToolchainContext,
    ) {
        self.acc.toolchain_context = Some(Arc::new(context));
    }

    fn record_exec_groups(
        &mut self,
        _key: &ConfiguredTargetKey,
        groups: crate::exec_groups::TargetExecGroups,
    ) {
        self.acc.exec_groups = Some(groups);
    }

    fn warn_once(&mut self, warning: String) {
        self.emit(Event::Warn(warning.into()));
    }

    fn warn(&mut self, warning: String) {
        self.emit(Event::Warn(warning.into()));
    }

    fn print(&mut self, line: &str) {
        self.emit(Event::Print(line.into()));
    }

    fn capture_cquery_edge(
        &mut self,
        from: &ConfiguredTargetKey,
        to: ConfiguredTargetKey,
        attribute: &str,
        tool: bool,
        aspect: bool,
    ) {
        if self.shared.options.cquery {
            self.emit(Event::CqueryEdge(Box::new(CqueryEdge {
                from: from.clone(),
                to,
                attribute: attribute.to_owned(),
                tool,
                aspect,
            })));
        }
    }

    fn capture_cquery_aspect_toolchain_context(
        &mut self,
        config: ConfigId,
        owner: &str,
        context: &ToolchainContextKey,
    ) -> Vec<u32> {
        if !self.shared.options.cquery {
            return Vec::new();
        }
        // The walk's candidates (Engine::capture_cquery_aspect_toolchain_context):
        // the target and host platforms, the registered execution platforms
        // (computed by the toolchain resolution just before), the context's
        // constraints and types; the replay keeps the captured rules.
        let mut labels = {
            let configurations = self
                .shared
                .configurations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let native = &configurations.get(config).native;
            vec![
                native.target_platform().clone(),
                native.host_platform.clone(),
            ]
        };
        if let Some(value) = self.cx.peek(&NodeKey::RegExecPlatforms(config))
            && let NodeValue::RegExecPlatforms(Ok(platforms)) = value.as_ref()
        {
            labels.extend(platforms.iter().map(|platform| platform.label.clone()));
        }
        labels.extend(context.exec_constraints.iter().cloned());
        labels.extend(
            context
                .types
                .iter()
                .map(|requirement| requirement.label.clone()),
        );
        let symbol = self.shared.cquery_symbols.context(config, owner, &labels);
        self.emit(Event::Cquery(Box::new(CqueryOp::Context {
            config,
            labels,
            symbol,
        })));
        vec![symbol]
    }

    fn cquery_rule(
        &mut self,
        key: &ConfiguredTargetKey,
        rule: &Arc<Rule>,
        incompatible: Option<Vec<(String, crate::configured_attributes::ConfigMatching)>>,
        direct: bool,
    ) {
        if self.shared.options.cquery {
            self.emit(Event::Cquery(Box::new(CqueryOp::Rule {
                key: key.clone(),
                rule: Arc::clone(rule),
                incompatible,
                direct,
            })));
        }
    }

    fn cquery_applications(
        &mut self,
        base: &ConfiguredTargetKey,
        collection: &crate::aspects::AspectCollection,
        rule: &Arc<Rule>,
    ) -> Vec<u32> {
        if !self.shared.options.cquery {
            return Vec::new();
        }
        let symbols = self.shared.cquery_symbols.applications(base, collection);
        self.emit(Event::Cquery(Box::new(CqueryOp::Applications {
            base: base.clone(),
            collection: collection.clone(),
            rule: Arc::clone(rule),
            symbols: symbols.clone(),
        })));
        symbols
    }

    fn cquery_request(&mut self, requester: &ConfiguredTargetKey, ids: Vec<u32>) {
        if self.shared.options.cquery {
            self.emit(Event::Cquery(Box::new(CqueryOp::Request {
                requester: requester.clone(),
                ids,
            })));
        }
    }

    fn cquery_aspect_targets(&mut self, id: u32, dependencies: &[u32]) {
        if self.shared.options.cquery {
            self.emit(Event::Cquery(Box::new(CqueryOp::AspectTargets {
                id,
                dependencies: dependencies.to_vec(),
            })));
        }
    }

    fn cquery_aspect_target(&mut self, id: u32, key: ConfiguredTargetKey) {
        if self.shared.options.cquery {
            self.emit(Event::Cquery(Box::new(CqueryOp::AspectTarget {
                id,
                label: key.label,
                config: key.config,
                exec_platform: key.exec_platform,
            })));
        }
    }

    fn cquery_propagated(
        &mut self,
        ids: &[u32],
        collection: &crate::aspects::AspectCollection,
        children: &[u32],
        attribute: &str,
        attached: &[Arc<crate::aspects::AspectDefinition>],
    ) {
        if self.shared.options.cquery {
            self.emit(Event::Cquery(Box::new(CqueryOp::Propagated {
                ids: ids.to_vec(),
                collection: collection.clone(),
                children: children.to_vec(),
                attribute: attribute.to_owned(),
                attached: attached.to_vec(),
            })));
        }
    }

    fn flush_pending(
        &mut self,
        _config_setting: &Rule,
        flags: &[ConfiguredTargetKey],
    ) -> Result<(), String> {
        let keep_going = self.shared.options.keep_going;
        if self.pooled() {
            if !self.cx.flags().linearized {
                // BAZEL_RS_EVAL_VERIFY_PHASE1: the sequential pass's.
                super::bodies::INLINE_REASONS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err(self.inline());
            }
            // S2, the CsMatch split: the flush is a marker the tape applies
            // at its position (the plan so far's phase 2, its errors there:
            // `linearize::driver`); the flags' FeatureFlagInfo comes from
            // their Ct2 nodes (`planned_feature_flag`).
            self.emit(Event::Flush);
            if keep_going {
                // --keep_going: the config_setting fails when one of its
                // flags failed (the walk's `plan_pending`). The pool's Ct2
                // values are of flags whose phase 2 succeeded (planned, or
                // speculated); a failing one is left to the sequential
                // pass.
                for flag in flags {
                    let node = NodeKey::Ct2(self.reached_variant(flag));
                    if let Err(missing) = self.need(node) {
                        return Err(self.stop(missing));
                    }
                }
            }
            return Ok(());
        }
        if self.cx.flags().linearized && self.cx.coord().defers() {
            // S3 pass 2: the sequential pass's flush is a marker too (its
            // flags' FeatureFlagInfo speculated, its failure the walk's).
            self.emit(Event::Flush);
            if keep_going {
                // The flags' phase 2 decides (every deferred flush's walk
                // first, this marker's included).
                let shared = self.shared;
                let mut coord = self.cx.coord();
                coord.linearize_all(shared)?;
                return keep_going_flags(&coord, flags);
            }
            return Ok(());
        }
        self.emit(Event::Flush);
        // BAZEL_RS_ANALYSIS=eval: pass 1 up to here, then the flush's
        // phase 2 (the walk's `plan_pending`; worker C's driver).
        let shared = self.shared;
        let own = self.cx.current();
        let mut coord = self.cx.coord();
        // The flag's providers are the planning state's: every deferred
        // flush's phase 2 runs first (S3, pass 2).
        let result = coord.linearize_all(shared);
        if result.is_err() {
            // This attempt reports the failure of its own flush (the walk's
            // `?`); another config_setting's is the driver's.
            coord.flush_failure_delivered(own);
        }
        result?;
        if keep_going {
            return keep_going_flags(&coord, flags);
        }
        Ok(())
    }

    fn planned_feature_flag(
        &mut self,
        key: &ConfiguredTargetKey,
    ) -> Option<crate::feature_flags::FeatureFlagValue> {
        // The flag's CT2 node (S2: its providers as the walk's flush
        // planned them; the variant this attempt reached).
        let ct = self.reached_variant(key);
        let node = NodeKey::Ct2(ct);
        self.memo_use(&node);
        match self.need(node) {
            Ok(value) => match value.as_ref() {
                NodeValue::Ct2(value) => value
                    .reads
                    .providers
                    .as_ref()?
                    .get(crate::feature_flags::PROVIDER_ID)
                    .and_then(|provider| crate::feature_flags::value_of(provider.value())),
                _ => None,
            },
            Err(missing) => {
                self.stop(missing);
                None
            }
        }
    }

    fn platform_tree(&self) -> bool {
        self.platform_tree
    }

    fn platform_info(
        &mut self,
        label: &Label,
        config: ConfigId,
    ) -> Result<Arc<PlatformInfo>, PlatformError> {
        let key = NodeKey::Platform(ConfiguredTargetKey::new(label.clone(), config));
        self.memo_use(&key);
        match self.need(key) {
            Ok(value) => match value.as_ref() {
                NodeValue::Platform(result) => result.clone(),
                _ => Err(PlatformError::Other(
                    "internal error: a Platform key with another value".to_owned(),
                )),
            },
            Err(Missing::BackEdge(_)) => Err(PlatformError::Other(format!(
                "platform {} is needed while it is being resolved; this is not implemented in the native profile",
                crate::rule_declarations::canonical_form(label)
            ))),
            Err(missing) => Err(PlatformError::Other(self.stop(missing))),
        }
    }

    fn registered_toolchains(
        &mut self,
        config: ConfigId,
    ) -> Result<Arc<RegisteredToolchains>, ResolutionError> {
        let key = NodeKey::RegToolchains(config);
        self.memo_use(&key);
        match self.need(key) {
            Ok(value) => match value.as_ref() {
                NodeValue::RegToolchains(result) => result.clone(),
                _ => Err(ResolutionError::Propagated(
                    "internal error: a RegToolchains key with another value".to_owned(),
                )),
            },
            Err(Missing::BackEdge(_)) => Err(ResolutionError::Propagated(
                super::phase1::REGISTRATION_IN_PROGRESS.to_owned(),
            )),
            Err(missing) => Err(ResolutionError::Propagated(self.stop(missing))),
        }
    }

    fn registered_toolchains_in_progress(&mut self, config: ConfigId) -> bool {
        super::bodies::in_progress(&NodeKey::RegToolchains(config))
    }

    fn set_computing_toolchain(&mut self, _label: &Label) {}

    fn record_toolchain_cycle_report(&mut self, _config: ConfigId, _report: String) {}

    fn take_toolchain_cycle_report(&mut self, _config: ConfigId) -> Option<String> {
        self.take_cycle_report(true)
    }

    fn open_cycle_report(&mut self, toolchains: bool, tail: &str) -> Option<String> {
        Some(chains::open_report(toolchains, tail.to_owned()))
    }

    fn registered_execution_platforms(
        &mut self,
        config: ConfigId,
        _requester: &Label,
    ) -> Result<ExecutionPlatforms, ResolutionError> {
        let key = NodeKey::RegExecPlatforms(config);
        self.memo_use(&key);
        match self.need(key) {
            Ok(value) => match value.as_ref() {
                NodeValue::RegExecPlatforms(result) => result.clone(),
                _ => Err(ResolutionError::Propagated(
                    "internal error: a RegExecPlatforms key with another value".to_owned(),
                )),
            },
            Err(Missing::BackEdge(_)) => Err(ResolutionError::Propagated(
                super::phase1::REGISTRATION_IN_PROGRESS.to_owned(),
            )),
            Err(missing) => Err(ResolutionError::Propagated(self.stop(missing))),
        }
    }

    fn execution_platforms_in_progress(&mut self, config: ConfigId) -> bool {
        super::bodies::in_progress(&NodeKey::RegExecPlatforms(config))
    }

    fn record_execution_platform_cycle_report(&mut self, _config: ConfigId, _report: String) {}

    fn take_execution_platform_cycle_report(&mut self, _config: ConfigId) -> Option<String> {
        self.take_cycle_report(false)
    }

    fn exec_transition(&mut self, config: ConfigId, platform: &Label) -> Result<ConfigId, String> {
        let key = NodeKey::ExecCfg(config, platform.clone());
        self.memo_use(&key);
        match self.need(key) {
            Ok(value) => match value.as_ref() {
                NodeValue::ExecCfg(result) => result.clone(),
                _ => Err("internal error: an ExecCfg key with another value".to_owned()),
            },
            Err(missing) => Err(self.stop(missing)),
        }
    }

    fn flag_scope(&mut self, label: &Label) -> Result<bool, String> {
        let key = NodeKey::FlagScope(label.clone());
        self.memo_use(&key);
        match self.need(key) {
            Ok(value) => match value.as_ref() {
                NodeValue::FlagScope(result) => result.clone(),
                _ => Err("internal error: a FlagScope key with another value".to_owned()),
            },
            Err(missing) => Err(self.stop(missing)),
        }
    }

    fn transition_details_for(
        &mut self,
        settings: Vec<Label>,
    ) -> Result<TransitionDetails, String> {
        let key = NodeKey::TransitionDetails(settings);
        self.memo_use(&key);
        match self.need(key) {
            Ok(value) => match value.as_ref() {
                NodeValue::TransitionDetails(result) => result.clone(),
                _ => Err("internal error: a TransitionDetails key with another value".to_owned()),
            },
            Err(missing) => Err(self.stop(missing)),
        }
    }

    fn transition_node(
        &mut self,
        key: &TransitionCacheKey,
        input: &dyn Fn() -> super::host::TransitionInput,
    ) -> Option<Result<TransitionConfigurations, crate::starlark_transitions::Failure>> {
        self.shared
            .transitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(*key)
            .or_insert_with(|| Arc::new(input()));
        let node = NodeKey::Transition(*key);
        match self.need(node.clone()) {
            Ok(value) => match value.as_ref() {
                NodeValue::Transition(Ok(applied)) => {
                    // The walk's miss runs the application here (its memo
                    // uses, prints): replayed at the first linearized use,
                    // the prints again at every later one (pass 1).
                    self.memo_use(&node);
                    Some(Ok(Arc::clone(&applied.configurations)))
                }
                // A failure is not memoized: the requester applies it.
                _ => None,
            },
            Err(missing) => Some(Err(crate::starlark_transitions::Failure {
                events: Vec::new(),
                message: self.stop(missing),
            })),
        }
    }

    fn transition_cache_get(
        &mut self,
        _key: &TransitionCacheKey,
    ) -> Option<(TransitionConfigurations, Vec<String>)> {
        // `Transition` nodes (a failure is applied again, as the walk does).
        None
    }

    fn transition_cache_put(
        &mut self,
        _key: TransitionCacheKey,
        _value: (TransitionConfigurations, Vec<String>),
    ) {
    }

    fn claim_toolchain_implementation(
        &mut self,
        key: ConfiguredTargetKey,
        exec_platform: &Label,
        location: Option<&str>,
    ) -> Option<Label> {
        // Pass 1 decides the first claim in DFS order and a conflict with
        // another body's (the walk's error there); the attempt knows its
        // own claims only.
        self.emit(Event::ToolchainImpl(Box::new(ToolchainImpl {
            implementation: key.clone(),
            exec_platform: exec_platform.clone(),
            location: location.map(str::to_owned),
        })));
        match self.claimed.get(&key) {
            Some(existing) => Some(existing.clone()),
            None => {
                self.claimed.insert(key, exec_platform.clone());
                None
            }
        }
    }

    fn forced_exec(&mut self, key: &ConfiguredTargetKey) -> Option<Label> {
        match &self.own {
            Some(own) if own.key == *key => own.forced_exec.clone(),
            _ => self.claimed.get(key).cloned(),
        }
    }

    fn resolving_aspect_toolchains(&self) -> bool {
        self.resolving_aspect_toolchains
    }

    fn set_resolving_aspect_toolchains(&mut self, resolving: bool) {
        self.resolving_aspect_toolchains = resolving;
    }

    // The aspect memos (S2): first-visit in the walk, computed again by
    // every attempt here; the computation's events form a scope that pass 1
    // replays at the first linearized use only (later ones are the walk's
    // memo hits; their values must equal the first's).
    fn aspect_predicate(&mut self, memo: &(Label, String)) -> Option<bool> {
        self.memo_begin(&("aspect predicate", memo));
        None
    }

    fn set_aspect_predicate(&mut self, memo: (Label, String), value: bool) {
        self.memo_end(&value);
        self.publish(Published::AspectPredicate(memo, value));
    }

    fn aspect_attr_aspects(
        &mut self,
        memo: &(ConfiguredTargetKey, String),
    ) -> Option<(Option<Arc<[String]>>, Option<Arc<[String]>>)> {
        self.memo_begin(&("aspect attr_aspects", memo));
        None
    }

    fn set_aspect_attr_aspects(
        &mut self,
        memo: (ConfiguredTargetKey, String),
        value: (Option<Arc<[String]>>, Option<Arc<[String]>>),
    ) {
        self.memo_end(&value);
        self.publish(Published::AspectAttrAspects(memo, value));
    }

    fn aspect_toolchains(&mut self, memo: &(ConfigId, String)) -> Option<Arc<AspectToolchains>> {
        self.memo_begin(&("aspect toolchains", memo));
        None
    }

    fn set_aspect_toolchains(&mut self, memo: (ConfigId, String), value: Arc<AspectToolchains>) {
        self.memo_end(&value);
        self.publish(Published::AspectToolchains(memo, value));
    }

    fn aspect_attribute_configs(
        &mut self,
        memo: &(ConfiguredTargetKey, String),
    ) -> Option<Arc<BTreeMap<String, TransitionConfigurations>>> {
        self.memo_begin(&("aspect attribute configurations", memo));
        None
    }

    fn set_aspect_attribute_configs(
        &mut self,
        memo: (ConfiguredTargetKey, String),
        value: Arc<BTreeMap<String, TransitionConfigurations>>,
    ) {
        self.memo_end(&value);
        self.publish(Published::AspectAttributeConfigs(memo, value));
    }

    fn memo_failed(&mut self) {
        self.emit(Event::MemoFailed);
    }
}

/// The CtKey of an edge to `rule`'s `key` from a context inside a
/// platform's tree or not, forced to an execution platform or not,
/// normalized (S2: the context's variant; pass 1 decides which variant is
/// the configured target).
pub(crate) fn edge_ct_key(
    no_config: bool,
    rule: &Rule,
    key: ConfiguredTargetKey,
    platform_tree: bool,
    forced_exec: Option<Label>,
) -> CtKey {
    // platform_tree is kept for every rule of a tree: the context
    // propagates to the rule's dependencies (CtKey::normalized's per-rule
    // rule would let a filegroup's genrule dependency escape the empty
    // configuration).
    CtKey {
        key,
        platform_tree,
        forced_exec,
    }
    .normalized(Observes {
        no_config,
        toolchain_resolution: uses_toolchain_resolution(rule),
        exec_edges: true,
    })
}

/// A digest of a value's Debug form (memo scopes).
fn digest(value: &impl std::fmt::Debug) -> u64 {
    use std::hash::BuildHasher;
    crate::fast_hash::FxBuildHasher::default().hash_one(format!("{value:?}"))
}

/// The phase-1 node bodies: the value of `key` (S1: the coordinator's
/// loading nodes run on the engine).
pub(crate) fn body(
    shared: &EvalShared,
    cx: &mut dyn Phase1Cx<'_>,
    key: &NodeKey,
) -> Result<NodeValue, Missing> {
    match key {
        NodeKey::Pkg(package) => super::loading::package_body(shared, cx, package),
        NodeKey::Tgt(label) => super::loading::target_body(shared, cx, label),
        NodeKey::Group(label) => super::loading::group_body(shared, cx, label),
        NodeKey::Src(label) => {
            let mut host = EvalHost::new(shared, cx, None, false);
            let visibility = host.source_visibility(label);
            let result = host
                .visible(&visibility, &label.package_id(), None)
                .map(|_| ());
            let result = host.finish(result)?;
            Ok(NodeValue::Src(result))
        }
        NodeKey::Ct1(ct) => {
            let mut host = EvalHost::new(shared, cx, Some(ct.clone()), ct.platform_tree);
            let result = host.ct1(ct.key.clone());
            host.finish_ct1(result)
        }
        NodeKey::Platform(platform) => {
            let mut host = EvalHost::new(shared, cx, None, true);
            host.fresh_chain = true;
            let result = host.compute_platform_info(&platform.label, platform.config);
            Ok(NodeValue::Platform(host.finish(result)?))
        }
        NodeKey::RegToolchains(config) => {
            let mut host = EvalHost::new(shared, cx, None, false);
            host.fresh_chain = true;
            host.registration_hints = registration_hints().then_some(*config);
            let result = host.compute_registered_toolchains(*config);
            Ok(NodeValue::RegToolchains(host.finish(result)?))
        }
        NodeKey::RegExecPlatforms(config) => {
            let mut host = EvalHost::new(shared, cx, None, false);
            host.fresh_chain = true;
            let result = host.compute_execution_platforms(*config);
            Ok(NodeValue::RegExecPlatforms(host.finish(result)?))
        }
        NodeKey::ExecCfg(config, platform) => {
            let mut host = EvalHost::new(shared, cx, None, false);
            let result = host.compute_exec_transition(*config, platform);
            Ok(NodeValue::ExecCfg(host.finish(result)?))
        }
        NodeKey::FlagScope(label) => {
            let mut host = EvalHost::new(shared, cx, None, false);
            let result = host.compute_flag_scope(label);
            Ok(NodeValue::FlagScope(host.finish(result)?))
        }
        NodeKey::TransitionDetails(settings) => {
            let mut host = EvalHost::new(shared, cx, None, false);
            let result = host.compute_transition_details(settings);
            Ok(NodeValue::TransitionDetails(host.finish(result)?))
        }
        NodeKey::Ct2(ct)
            if cx.flags().linearized && (shared.loading.pooled_here() || cx.coord().defers()) =>
        {
            flag_ct2(shared, cx, ct)
        }
        NodeKey::Ct2(ct) => {
            // S2: the phase 2 of a config_setting's Starlark flag_values key
            // (its FeatureFlagInfo): the walk's flush at the config_setting's
            // `Flush` planned it (pass 1 up to there, the plan so far's
            // phase 2: today's path, on the coordinator); its providers. S3
            // makes CT2 a node of its own.
            let mut coord = cx.coord();
            let error = coord.linearize_all(shared).err();
            let providers = coord
                .engine
                .action_planning
                .as_ref()
                .and_then(|state| state.custom_providers.get(&ct.key).cloned());
            Ok(NodeValue::Ct2(Arc::new(super::super::value::Ct2Value {
                reads: super::super::value::Ct2Reads {
                    providers,
                    ..Default::default()
                },
                delta: std::sync::Mutex::new(None),
                error,
            })))
        }
        NodeKey::Transition(key) => {
            let input = shared
                .transitions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(key)
                .cloned();
            let Some(input) = input else {
                return Ok(NodeValue::Transition(Err(
                    "internal error: a Transition node without its input".to_owned(),
                )));
            };
            let mut host = EvalHost::new(shared, cx, None, false);
            let result = host.compute_transition(
                &input.def,
                input.kind,
                &input.target,
                input.from,
                &input.attributes,
                input.platform_flags,
            );
            let result = host.finish(result)?;
            Ok(NodeValue::Transition(
                result
                    .map(|(configurations, printed)| TransitionValue {
                        configurations,
                        printed: printed.into(),
                    })
                    .map_err(|failure| failure.message),
            ))
        }
        NodeKey::CsMatch(ct) => {
            // S1: the matching is the config_setting's CT1 result (the
            // Starlark flag_values split needing CT2 is S2).
            let value = cx.need_one(NodeKey::Ct1(ct.clone()))?;
            Ok(NodeValue::CsMatch(match value.as_ref() {
                NodeValue::Ct1(value) => match &value.outcome {
                    Ok(ok) => ok
                        .node
                        .matching
                        .as_deref()
                        .cloned()
                        .ok_or_else(|| format!("{} is not a config_setting", ct.key.label)),
                    Err(error) => Err(error.clone()),
                },
                _ => Err("internal error: a CT1 key with another value".to_owned()),
            }))
        }
        other => Ok(NodeValue::Status(Err(format!(
            "internal error: {} nodes are not phase-1 nodes (stage S1)",
            other.kind()
        )))),
    }
}

/// `--keep_going`: a config_setting's flush fails when one of its Starlark
/// flag keys failed in phase 2 (the walk's `plan_pending`).
fn keep_going_flags(
    coord: &super::bodies::Coord<'_>,
    flags: &[ConfiguredTargetKey],
) -> Result<(), String> {
    for flag in flags {
        if let Some(error) = coord.engine.keep_going_state.failure_of(flag) {
            return Err(error);
        }
    }
    Ok(())
}

/// A Starlark flag's phase 2 on the pool (S2, the CsMatch split): the
/// providers the tape's flush planned, if it ran already, else a
/// speculative phase 2 of the flag's subtree (`speculate`), whose
/// FeatureFlagInfo is compared with the planned one at the flush. What
/// cannot be speculated waits for the sequential pass (its flush).
fn flag_ct2(
    shared: &EvalShared,
    cx: &mut dyn Phase1Cx<'_>,
    ct: &CtKey,
) -> Result<NodeValue, Missing> {
    let value = |providers| {
        Ok(NodeValue::Ct2(Arc::new(super::super::value::Ct2Value {
            reads: super::super::value::Ct2Reads {
                providers,
                ..Default::default()
            },
            delta: std::sync::Mutex::new(None),
            error: None,
        })))
    };
    // What a flush planned already (when the coordinator is free: else
    // the speculation gives the same providers).
    if let Some(planned) = cx
        .try_coord()
        .and_then(|coord| coord.planned_providers(&ct.key))
    {
        return value(planned);
    }
    // The flag's phase 1 is done (its consumer analyzed it first).
    cx.need_one(NodeKey::Ct1(ct.clone()))?;
    let Some(providers) = super::speculate::flag_providers(shared, cx, ct) else {
        if !shared.loading.pooled_here() {
            // The sequential pass (S3 pass 2 deferring): the ordered
            // flushes' phase 2, then the planned providers.
            let mut coord = cx.coord();
            let error = coord.linearize_all(shared).err();
            let providers = coord
                .engine
                .action_planning
                .as_ref()
                .and_then(|state| state.custom_providers.get(&ct.key).cloned());
            return Ok(NodeValue::Ct2(Arc::new(super::super::value::Ct2Value {
                reads: super::super::value::Ct2Reads {
                    providers,
                    ..Default::default()
                },
                delta: std::sync::Mutex::new(None),
                error,
            })));
        }
        super::bodies::INLINE_REASONS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        cx.missing_here();
        return Err(Missing::Repo(super::bodies::INLINE.to_owned()));
    };
    let flag = providers
        .as_ref()
        .and_then(|providers| providers.get(crate::feature_flags::PROVIDER_ID))
        .and_then(|provider| crate::feature_flags::value_of(provider.value()));
    // Checked against the planned value later (without waiting for the
    // coordinator here).
    let key = ct.key.clone();
    cx.defer(Box::new(move |coord| coord.speculated_flag(key, flag)));
    value(providers)
}

/// Whether an edge to `rule` observes an empty configuration (kept for
/// reference by S2's normalization: genrules, Starlark test rules and
/// exec-transition edges fail there).
#[allow(dead_code)]
pub(crate) fn exec_edges(rule: &Rule, edges: &[super::super::super::Edge]) -> bool {
    let license_kinds = rule
        .custom
        .as_ref()
        .is_some_and(|custom| custom.schema.contains_key("license_kinds"));
    matches!(rule.kind, RuleKind::Genrule)
        || rule
            .custom
            .as_ref()
            .is_some_and(|custom| custom.declaration.builtin.kind.test && !license_kinds)
        || (!license_kinds
            && edges
                .iter()
                .any(|edge| crate::engine::edge_has_exec(rule, edge)))
}

/// The evaluator's loading services for a registration pattern expansion.
struct RegistrationHost<'h, 'c, 'e>(&'h mut EvalHost<'c, 'e>);

impl super::super::super::RegistrationLoader for RegistrationHost<'_, '_, '_> {
    fn repositories(&self) -> &Arc<RepositorySet> {
        &self.0.shared.repositories
    }

    fn load(&mut self, package: &PackageId) -> Result<Arc<crate::package::Package>, String> {
        self.0.package(package).map(|pkg| Arc::clone(&pkg.package))
    }

    fn lookup(&mut self, label: &Label) -> Result<(), String> {
        Host::target(self.0, label).map(|_| ())
    }

    fn warn(&mut self, warning: String) {
        self.0.emit(Event::Warn(warning.into()));
    }

    /// A registered toolchain the expansion found: its analysis is
    /// scheduled on the pool now (the RegToolchains body analyzes the
    /// registered toolchains after the whole expansion, which demands
    /// every pattern's repository one after another; ~/code's first ones,
    /// the zig toolchains, pull the 15,185-file `@zig_config` package).
    /// Not waited for: the body's own hint after the expansion is.
    fn found(&mut self, labels: &[Label]) {
        let Some(config) = self.0.registration_hints else {
            return;
        };
        let deps: Vec<(Label, ConfigId)> =
            labels.iter().map(|label| (label.clone(), config)).collect();
        self.0.hint_keys(&deps);
    }
}

/// `BAZEL_RS_EVAL_REGISTRATION_HINTS` (on; `0` off): registered toolchains
/// hinted as the expansion finds them ([`RegistrationHost::found`]).
fn registration_hints() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        // snapshot-unrecorded: a scheduling switch; the analysis is the same.
        std::env::var_os("BAZEL_RS_EVAL_REGISTRATION_HINTS").is_none_or(|value| value != "0")
    })
}
