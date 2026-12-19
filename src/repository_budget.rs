//! Conservative host-allocation profile (BUILD-time preflights, JSON, module
//! attribute conversion). Module extension preparation uses
//! [`HostBudget::unbounded`]: Bazel bounds no extension result.
//!
//! This is not a process memory limit or a sandbox. Each bounded phase has
//! a cumulative weighted-byte / node budget. Borrowed inputs are charged
//! before copying: 128 bytes per node and eight bytes per payload byte
//! reserve space for retained copies, projection, and escaped JSON. Whole
//! schemas (including overridden and mandatory defaults) are charged deliberately:
//! this is a resource profile, not eager attribute validation or Bazel semantics.
//!
//! Bazel bounds none of these phases (no attribute, package_group or JSON
//! size limit; json.decode/encode fail only on a stack overflow, Json.java:
//! 123-130, 384-394), so a ceiling a legitimate package reaches is a parity
//! bug (docs/MEMORY.md, "Host preparation budgets"). The ceilings
//! therefore follow the process memory cap the command installed
//! ([`crate::memory_limit::installed_cap_mb`]): a phase may reserve the cap
//! in weighted bytes ([`default_ceilings`]). The weights overstate the real
//! allocation several-fold (a 12 MB `json.encode` result is charged about
//! 1 GB: eight per payload byte, more than once, and 128 per node), so a
//! phase at the ceiling still allocates well below the cap: only an input
//! that would exhaust the cap anyway fails here (before copying it), never
//! a package that fits. Without an installed cap (library callers, unit
//! tests) the ceilings are the fixed 64 MiB weighted bytes / 100,000 nodes,
//! also the floor.

use crate::custom_rule::{AttrSpec, AttrValue};
use crate::extension_calls::RecordedValue;
use std::collections::BTreeMap;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_NODES: usize = 100_000;
const MAX_DEPTH: usize = 64;
const COPY_WEIGHT: usize = 8;
const NODE_BYTES: usize = 128;

#[derive(Clone, Debug)]
pub(crate) struct HostBudget {
    bytes: usize,
    nodes: usize,
    max_bytes: usize,
    max_nodes: usize,
}

impl Default for HostBudget {
    fn default() -> Self {
        let (max_bytes, max_nodes) = default_ceilings();
        Self::with_ceilings(max_bytes, max_nodes)
    }
}

/// The weighted-byte and node ceilings of [`HostBudget::default`]: the
/// installed memory cap and the nodes that reserve it
/// ([`ceilings_for_cap`]), the fixed profile without a cap.
pub(crate) fn default_ceilings() -> (usize, usize) {
    ceilings_for_cap(crate::memory_limit::installed_cap_mb())
}

/// [`default_ceilings`] for a memory cap in MB: never below the fixed
/// 64 MiB / 100,000-node profile.
pub(crate) fn ceilings_for_cap(cap_mb: Option<u64>) -> (usize, usize) {
    let Some(cap_mb) = cap_mb else {
        return (MAX_BYTES, MAX_NODES);
    };
    let cap = usize::try_from(cap_mb.saturating_mul(1 << 20)).unwrap_or(usize::MAX);
    let bytes = cap.max(MAX_BYTES);
    (bytes, (bytes / NODE_BYTES).max(MAX_NODES))
}

impl HostBudget {
    /// No byte or node ceiling: module extension preparation (bound tags,
    /// recorded repository calls, generated repository specs). Bazel bounds
    /// neither the size nor the number of extension results; only arithmetic
    /// overflow and the nesting depth still fail.
    pub(crate) fn unbounded() -> Self {
        Self::with_ceilings(usize::MAX, usize::MAX)
    }

    /// Change ceilings only; weights, depth, and reservation semantics stay fixed.
    pub(crate) fn with_ceilings(max_bytes: usize, max_nodes: usize) -> Self {
        Self {
            bytes: 0,
            nodes: 0,
            max_bytes,
            max_nodes,
        }
    }

    #[cfg(test)]
    pub(crate) fn usage(&self) -> (usize, usize) {
        (self.bytes, self.nodes)
    }

    /// Commit compound reservations only after every component succeeds.
    pub(crate) fn transaction(
        &mut self,
        reserve: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut candidate = self.clone();
        reserve(&mut candidate)?;
        *self = candidate;
        Ok(())
    }

    fn add_bytes(&mut self, bytes: usize) -> Result<(), String> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|n| *n <= self.max_bytes)
            .ok_or_else(|| {
                let ceiling = if self.max_bytes.is_multiple_of(1024 * 1024) {
                    format!("{} MiB", self.max_bytes / (1024 * 1024))
                } else {
                    format!("{} bytes", self.max_bytes)
                };
                format!("host preparation weighted byte limit exceeded ({ceiling})")
            })?;
        Ok(())
    }

    /// Charge a borrowed payload, reserving space for copies and JSON escaping.
    pub(crate) fn bytes(&mut self, bytes: usize) -> Result<(), String> {
        let bytes = bytes
            .checked_mul(COPY_WEIGHT)
            .ok_or_else(|| "host preparation weighted byte limit exceeded (overflow)".to_owned())?;
        self.add_bytes(bytes)
    }

    pub(crate) fn node(&mut self) -> Result<(), String> {
        self.nodes = self
            .nodes
            .checked_add(1)
            .filter(|n| *n <= self.max_nodes)
            .ok_or_else(|| {
                format!(
                    "host preparation node limit exceeded ({} nodes)",
                    self.max_nodes
                )
            })?;
        self.add_bytes(NODE_BYTES)
    }

    pub(crate) fn string(&mut self, value: &str) -> Result<(), String> {
        self.node()?;
        self.bytes(value.len())
    }

    pub(crate) fn schema(&mut self, schema: &BTreeMap<String, AttrSpec>) -> Result<(), String> {
        self.node()?;
        for (name, spec) in schema {
            self.string(name)?;
            self.spec(spec)?;
        }
        Ok(())
    }

    pub(crate) fn spec(&mut self, spec: &AttrSpec) -> Result<(), String> {
        self.node()?;
        self.attr_value(&spec.default)?;
        // Preserve the existing cost and serialization profile of empty metadata.
        if !spec.required_providers.is_empty() {
            self.node()?;
            for clause in &spec.required_providers {
                self.node()?;
                for provider in clause {
                    self.node()?;
                    self.string(&provider.id)?;
                    self.string(&provider.display_name)?;
                }
            }
        }
        // Retained load-time declarations; empty metadata keeps the old cost.
        if !spec.declaration.is_default() {
            let declaration = &spec.declaration;
            self.node()?;
            for text in declaration
                .file_types
                .iter()
                .flatten()
                .chain(&declaration.aspects)
                .chain(declaration.allow_rules.iter().flatten())
                .chain(&declaration.flags)
            {
                self.string(text)?;
            }
            for allowed in &declaration.values {
                self.string(&allowed.display)?;
                if let Some(value) = &allowed.value {
                    self.attr_value(value)?;
                }
            }
            if let crate::rule_declarations::Cfg::Starlark {
                definition,
                inputs,
                outputs,
                ..
            } = &declaration.cfg
            {
                self.string(definition)?;
                for text in inputs.iter().chain(outputs) {
                    self.string(text)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn attr_value(&mut self, value: &AttrValue) -> Result<(), String> {
        self.node()?;
        match value {
            AttrValue::String(value) => self.bytes(value.len())?,
            AttrValue::Strings(values) | AttrValue::Labels(values) | AttrValue::Outputs(values) => {
                for value in values {
                    self.string(value)?;
                }
            }
            AttrValue::StringDict(entries) => {
                for (key, value) in entries {
                    self.string(key)?;
                    self.string(value)?;
                }
            }
            AttrValue::StringListDict(entries) | AttrValue::LabelListDict(entries) => {
                for (key, values) in entries {
                    self.string(key)?;
                    self.node()?;
                    for value in values {
                        self.string(value)?;
                    }
                }
            }
            AttrValue::Label(value) | AttrValue::Output(value) => {
                if let Some(value) = value {
                    self.string(value)?;
                }
            }
            AttrValue::Int(_) | AttrValue::Bool(_) => {}
            AttrValue::Ints(values) => {
                for _ in values {
                    self.node()?;
                }
            }
            AttrValue::LabelKeyedStringDict(entries) | AttrValue::StringKeyedLabelDict(entries) => {
                for (key, value) in entries {
                    self.string(key)?;
                    self.string(value)?;
                }
            }
        }
        Ok(())
    }

    fn depth(&mut self, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("host preparation maximum depth limit exceeded (64)".to_owned());
        }
        self.node()
    }

    pub(crate) fn json(&mut self, value: &serde_json::Value, depth: usize) -> Result<(), String> {
        self.depth(depth)?;
        match value {
            serde_json::Value::String(value) => self.bytes(value.len())?,
            serde_json::Value::Array(values) => {
                for value in values {
                    self.json(value, depth + 1)?;
                }
            }
            serde_json::Value::Object(values) => {
                for (name, value) in values {
                    self.string(name)?;
                    self.json(value, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn recorded(&mut self, value: &RecordedValue, depth: usize) -> Result<(), String> {
        self.depth(depth)?;
        match value {
            RecordedValue::String(value) | RecordedValue::Label(value) => {
                self.bytes(value.len())?
            }
            RecordedValue::List(values) => {
                for value in values {
                    self.recorded(value, depth + 1)?;
                }
            }
            RecordedValue::Dict(values) => {
                for (name, value) in values {
                    self.string(name)?;
                    self.recorded(value, depth + 1)?;
                }
            }
            RecordedValue::LabelKeyedDict(values) => {
                for (key, value) in values {
                    self.recorded(key, depth + 1)?;
                    self.recorded(value, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custom_rule::AttrKind;

    #[test]
    fn ceilings_follow_the_memory_cap_with_the_fixed_profile_as_floor() {
        assert_eq!(ceilings_for_cap(None), (MAX_BYTES, MAX_NODES));
        // The 2 GB cap of the test suites: 2 GiB weighted, 16 Mi nodes.
        assert_eq!(
            ceilings_for_cap(Some(2048)),
            (2 << 30, (2 << 30) / NODE_BYTES)
        );
        // The default 16 GB cap: 16 GiB, 128 Mi nodes.
        assert_eq!(
            ceilings_for_cap(Some(16384)),
            (16 << 30, (16 << 30) / NODE_BYTES)
        );
        // Never below the fixed profile (the minimum cap is 256 MB).
        let (bytes, nodes) = ceilings_for_cap(Some(32));
        assert_eq!(bytes, MAX_BYTES);
        assert!(nodes >= MAX_NODES);
        // 150,000 attribute strings (the fixed profile's node limit is
        // 100,000) fit any cap from the 256 MB minimum up.
        let (bytes, nodes) = ceilings_for_cap(Some(256));
        let mut budget = HostBudget::with_ceilings(bytes, nodes);
        for _ in 0..150_000 {
            budget.string("srcs/file_with_a_typical_name.txt").unwrap();
        }
    }

    #[test]
    fn the_extension_budget_has_no_byte_or_node_ceiling() {
        let mut budget = HostBudget::unbounded();
        for _ in 0..(MAX_NODES + 1) {
            budget.node().unwrap();
        }
        budget.bytes(MAX_BYTES).unwrap();
        assert!(budget.bytes(usize::MAX).unwrap_err().contains("overflow"));
    }

    #[test]
    fn ceilings_change_only_limits_and_preserve_exact_default_diagnostics() {
        for (max_bytes, max_nodes, byte_error, node_error) in [
            (
                MAX_BYTES,
                MAX_NODES,
                "host preparation weighted byte limit exceeded (64 MiB)",
                "host preparation node limit exceeded (100000 nodes)",
            ),
            (
                256 * 1024 * 1024,
                250_000,
                "host preparation weighted byte limit exceeded (256 MiB)",
                "host preparation node limit exceeded (250000 nodes)",
            ),
        ] {
            let mut bytes = HostBudget::with_ceilings(max_bytes, max_nodes);
            bytes.bytes(max_bytes / COPY_WEIGHT).unwrap();
            assert_eq!(bytes.usage(), (max_bytes, 0));
            assert_eq!(bytes.add_bytes(1).unwrap_err(), byte_error);
            assert_eq!(bytes.usage(), (max_bytes, 0));
            let mut nodes = HostBudget::with_ceilings(max_bytes, max_nodes);
            for _ in 0..max_nodes {
                nodes.node().unwrap();
            }
            assert_eq!(nodes.usage(), (max_nodes * NODE_BYTES, max_nodes));
            assert_eq!(nodes.node().unwrap_err(), node_error);
            assert_eq!(nodes.usage(), (max_nodes * NODE_BYTES, max_nodes));
        }
        // The actual non-JSON default path, not just an equivalent constructor.
        let mut default = HostBudget::default();
        default.bytes(MAX_BYTES / COPY_WEIGHT).unwrap();
        assert_eq!(
            default.bytes(1).unwrap_err(),
            "host preparation weighted byte limit exceeded (64 MiB)"
        );
        let mut default = HostBudget::default();
        for _ in 0..MAX_NODES {
            default.json(&serde_json::Value::Null, 0).unwrap();
        }
        assert_eq!(
            default.json(&serde_json::Value::Null, 0).unwrap_err(),
            "host preparation node limit exceeded (100000 nodes)"
        );
        assert_eq!(
            HostBudget::with_ceilings(129, 2)
                .add_bytes(130)
                .unwrap_err(),
            "host preparation weighted byte limit exceeded (129 bytes)"
        );
    }

    #[test]
    fn custom_ceilings_preserve_overflow_and_transaction_reservation_semantics() {
        let mut budget = HostBudget::with_ceilings(usize::MAX, usize::MAX);
        budget.add_bytes(1).unwrap();
        assert!(budget.bytes(usize::MAX).unwrap_err().contains("overflow"));
        assert_eq!(budget.usage(), (1, 0));
        assert!(budget.add_bytes(usize::MAX).is_err());
        assert_eq!(budget.usage(), (1, 0));
        budget.nodes = usize::MAX;
        assert!(budget.node().is_err());
        assert_eq!(budget.usage(), (1, usize::MAX));

        let mut budget = HostBudget::with_ceilings(NODE_BYTES, 3);
        budget.node().unwrap();
        // Existing node() commits the node count before its byte reservation.
        assert!(budget.node().is_err());
        assert_eq!(budget.usage(), (NODE_BYTES, 2));
        let before = budget.usage();
        assert!(budget.transaction(|candidate| candidate.node()).is_err());
        assert_eq!(budget.usage(), before);
        assert_eq!((budget.max_bytes, budget.max_nodes), (NODE_BYTES, 3));
        let mut budget = HostBudget::with_ceilings(512, 3);
        budget
            .transaction(|candidate| candidate.string("x"))
            .unwrap();
        assert_eq!(budget.usage(), (NODE_BYTES + COPY_WEIGHT, 1));
        let before = budget.usage();
        assert!(
            budget
                .transaction(|candidate| candidate.string(&"x".repeat(64)))
                .is_err()
        );
        assert_eq!(budget.usage(), before);
        assert_eq!((budget.max_bytes, budget.max_nodes), (512, 3));
        assert_eq!(
            budget.json(&serde_json::Value::Null, 65).unwrap_err(),
            "host preparation maximum depth limit exceeded (64)"
        );
        assert_eq!(budget.usage(), before);
    }

    #[test]
    fn string_dict_charges_root_keys_and_scalar_values_without_sequence_nodes() {
        let value =
            AttrValue::StringDict(vec![("z".into(), "first".into()), ("a".into(), "".into())]);
        let mut budget = HostBudget::default();
        budget.attr_value(&value).unwrap();
        assert_eq!(budget.nodes, 5);
        assert_eq!(budget.bytes, 5 * NODE_BYTES + COPY_WEIGHT * 7);
        let mut budget = HostBudget::default();
        budget.attr_value(&AttrValue::StringDict(vec![])).unwrap();
        assert_eq!((budget.nodes, budget.bytes), (1, NODE_BYTES));
        for value in [
            AttrValue::StringDict(vec![("x".repeat(1024 * 1024), "".into())]),
            AttrValue::StringDict(vec![("k".into(), "x".repeat(1024 * 1024))]),
        ] {
            let mut budget = HostBudget::default();
            for _ in 0..7 {
                budget.attr_value(&value).unwrap();
            }
            assert!(
                budget
                    .attr_value(&value)
                    .unwrap_err()
                    .contains("weighted byte limit")
            );
        }
        assert!(
            HostBudget::default()
                .attr_value(&AttrValue::StringDict(vec![
                    (String::new(), String::new());
                    50000
                ]))
                .unwrap_err()
                .contains("node limit")
        );
    }

    #[test]
    fn provider_metadata_is_charged_with_defaults_and_repeated_schemas() {
        let mut spec = AttrSpec {
            kind: AttrKind::Label,
            default: AttrValue::Label(None),
            mandatory: false,
            allow_files: false,
            allow_single_file: false,
            non_empty: false,
            required_providers: Vec::new(),
            declaration: Default::default(),
        };
        let mut empty = HostBudget::default();
        empty.spec(&spec).unwrap();
        assert_eq!((empty.nodes, empty.bytes), (2, 2 * NODE_BYTES));
        spec.required_providers = vec![vec![crate::providers::ProviderRequirement {
            id: "//defs:rules.bzl%P".into(),
            display_name: "P".into(),
        }]];
        let mut budget = HostBudget::default();
        budget.spec(&spec).unwrap();
        assert_eq!(budget.nodes, 7);
        assert_eq!(
            budget.bytes,
            7 * NODE_BYTES + COPY_WEIGHT * ("//defs:rules.bzl%P".len() + 1)
        );
        spec.required_providers[0][0].id = "x".repeat(1024 * 1024);
        let schema = BTreeMap::from([("dep".to_owned(), spec.clone())]);
        let mut budget = HostBudget::default();
        for _ in 0..7 {
            budget.schema(&schema).unwrap();
        }
        assert!(
            budget
                .schema(&schema)
                .unwrap_err()
                .contains("weighted byte limit")
        );
        spec.default = AttrValue::Label(Some("x".repeat(7 * 1024 * 1024)));
        assert!(
            HostBudget::default()
                .spec(&spec)
                .unwrap_err()
                .contains("weighted byte limit")
        );
        spec.default = AttrValue::Label(None);
        spec.required_providers[0][0].id.clear();
        spec.required_providers[0][0].display_name = "x".repeat(9 * 1024 * 1024);
        assert!(
            HostBudget::default()
                .spec(&spec)
                .unwrap_err()
                .contains("weighted byte limit")
        );
    }

    #[test]
    fn string_list_dict_charges_root_keys_sequences_and_elements() {
        let value = AttrValue::StringListDict(vec![
            ("z".into(), vec!["first".into(), "second".into()]),
            ("empty".into(), vec![]),
        ]);
        let mut budget = HostBudget::default();
        budget.attr_value(&value).unwrap();
        assert_eq!(budget.nodes, 7);
        assert_eq!(budget.bytes, 7 * NODE_BYTES + COPY_WEIGHT * (1 + 5 + 6 + 5));

        let mut budget = HostBudget::default();
        budget
            .attr_value(&AttrValue::StringListDict(vec![]))
            .unwrap();
        assert_eq!(budget.nodes, 1);
        for value in [
            AttrValue::StringListDict(vec![("x".repeat(1024 * 1024), vec![])]),
            AttrValue::StringListDict(vec![("x".into(), vec!["x".repeat(1024 * 1024)])]),
        ] {
            let mut budget = HostBudget::default();
            for _ in 0..7 {
                budget.attr_value(&value).unwrap();
            }
            assert!(
                budget
                    .attr_value(&value)
                    .unwrap_err()
                    .contains("weighted byte limit")
            );
        }
        let value =
            AttrValue::StringListDict(vec![(String::new(), vec![String::new(); MAX_NODES - 2])]);
        assert!(
            HostBudget::default()
                .attr_value(&value)
                .unwrap_err()
                .contains("node limit")
        );
    }

    #[test]
    fn defaults_and_repeated_schema_aliases_are_charged_without_copying() {
        let schema = BTreeMap::from([(
            "labels".to_owned(),
            AttrSpec {
                kind: AttrKind::LabelList,
                default: AttrValue::Labels(vec!["x".repeat(1024 * 1024)]),
                mandatory: false,
                allow_files: false,
                allow_single_file: false,
                non_empty: false,
                required_providers: Vec::new(),
                declaration: Default::default(),
            },
        )]);
        let mut budget = HostBudget::default();
        for _ in 0..7 {
            budget.schema(&schema).unwrap();
        }
        assert!(
            budget
                .schema(&schema)
                .unwrap_err()
                .contains("host preparation weighted byte limit")
        );
        let mut budget = HostBudget::default();
        budget
            .attr_value(&AttrValue::Label(Some("//:default".to_owned())))
            .unwrap();
        assert_eq!(
            budget.bytes,
            2 * NODE_BYTES + COPY_WEIGHT * "//:default".len()
        );
    }

    #[test]
    fn empty_nodes_unknown_nulls_depth_and_overflow_are_bounded() {
        let mut budget = HostBudget::default();
        for _ in 0..MAX_NODES {
            budget.json(&serde_json::Value::Null, 0).unwrap();
        }
        assert!(budget.node().unwrap_err().contains("node limit"));
        assert!(
            HostBudget::default()
                .bytes(usize::MAX)
                .unwrap_err()
                .contains("overflow")
        );
        let mut value = serde_json::Value::Null;
        for _ in 0..=MAX_DEPTH {
            value = serde_json::Value::Array(vec![value]);
        }
        assert!(
            HostBudget::default()
                .json(&value, 0)
                .unwrap_err()
                .contains("depth limit")
        );
        let mut budget = HostBudget::default();
        budget
            .json(&serde_json::json!({"unknown": null}), 0)
            .unwrap();
        assert_eq!(budget.nodes, 3);
        assert_eq!(budget.bytes, 3 * NODE_BYTES + COPY_WEIGHT * "unknown".len());
    }
}
