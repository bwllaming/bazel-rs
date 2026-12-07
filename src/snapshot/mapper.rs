//! Portable Args `map_each` functions (the analysis snapshot's P1; design:
//! docs/ANALYSIS_SNAPSHOT.md "Args map_each functions").
//!
//! A planned action whose Args expand a tree artifact at execution time
//! keeps its `map_each` callable (crate::command_line::Mapper): Bazel calls
//! it with every file of the tree, whose contents are known only once the
//! tree's producing action ran (StarlarkCustomCommandLine.applyMapEach). A
//! snapshot cannot hold the callable itself, nor its results. It holds a
//! description instead ([`MapperRef`]) from which the hit builds the very
//! same function again before anything executes:
//!
//! * the canonical label of the `.bzl` module whose evaluation created the
//!   function (its code map name), and
//! * either the module's top-level binding of that name (the function
//!   itself, [`Portable::Global`]), or — a nested `def` or `lambda`, as
//!   rules_js's `js_image_layer` passes with `allow_closure = True` — the
//!   function's code by its name and identifier span in that file, with
//!   what its `def` statement evaluated when it ran: the parameter defaults
//!   and the captured variables of the enclosing function
//!   ([`Portable::Def`], starlark::eval::PortableDef). Those values must be
//!   plain data ([`PortableValue`]: None, bool, int, string, list, tuple,
//!   dict, set, `struct()`, a Starlark provider instance, Label, File, a
//!   FilesToRunProvider as execution observes it, another portable
//!   function); anything else keeps the plan unsaved, as before
//!   (`map-each-deferred`).
//!
//! Every function-free container (P8: rules_py's closures capture the same
//! `PyLayerTierInfo` provider instance, its codec structs and group set) is
//! a [`SharedValue`]: hash-consed while planning describes (one value for
//! equal contents across all mappers), written once per plan section
//! (crate::snapshot::codec::shared_value), decoded to one `Arc` per
//! section, and allocated once per decoded value (so once per section) on a
//! frozen heap of its own that every function resolved from it references. Such
//! values are immutable and compared by contents in Starlark (frozen list,
//! dict, set and tuple, struct, provider instance: no identity operation),
//! so one shared value is observably the same as the distinct equal values
//! the analysis held. Containers holding a function (compared by identity)
//! are never shared.
//!
//! Soundness: the module's source files and everything its evaluation
//! read are inputs the snapshot validates (the analysis loaded the module;
//! [`settle`] loads it again inside the recording window), and a `.bzl`
//! module's evaluation is a deterministic function of them (no I/O, no
//! clock, no configuration). Evaluated again from the same sources it
//! compiles the same code at the same span, binds the same globals, and the
//! function instantiated from the description runs that code against them
//! with equal defaults and captured values: the same function, called by
//! the same expansion code at execution as without the snapshot. Planning
//! records a description only after checking, in the saving process, that
//!
//! 1. the function's globals are those of the module the invocation
//!    evaluated for that label (its BUILD-phase `.bzl` cache entry);
//! 2. the description instantiated against that module gives a function
//!    of the same code and module whose description is the same (a round
//!    trip of everything the instantiation takes);
//! 3. the module loads again — once inside a replay scope over the real
//!    repository set, which pins the repository roots and mappings its
//!    loads consult into the snapshot's pinned tables
//!    (crate::snapshot::replay), and once against a pinned set built from
//!    those tables, exactly as a hit loads it — and the description
//!    resolves there to a function with the same description.
//!
//! A hit ([`resolve_request`]) loads each module once against its pinned
//! set and resolves every description; any failure is a miss.

use crate::command_line::Mapper;
use crate::label::Label;
use crate::repository::RepositorySet;
use crate::request::PlannedRequest;
use crate::starlark_types::File;
use serde::{Deserialize, Serialize};
use starlark::environment::{FrozenModule, Module};
use starlark::eval::{PortableDef, PortableParamKind};
use starlark::values::dict::{AllocDict, DictRef};
use starlark::values::list::{AllocList, ListRef};
use starlark::values::set::SetRef;
use starlark::values::structs::{AllocStruct, StructRef};
use starlark::values::tuple::{AllocTuple, TupleRef};
use starlark::values::{FrozenHeapName, FrozenValue, Heap, OwnedFrozenValue, UnpackValue, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Portable functions nested in a captured value, at most.
const MAX_DEPTH: usize = 8;
/// Containers nested in a captured value, at most.
const MAX_NESTING: usize = 128;
/// Values in one description, counted as a tree (a shared value once per
/// reference), at most: bounds comparing and hashing descriptions whose
/// values share parts (a DAG) however a hit's decoding shares them.
const MAX_EXPANDED: u64 = 1 << 20;

/// A `map_each` function by reference: its defining module and how the
/// function is found or instantiated there.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct MapperRef {
    /// The canonical label of the `.bzl` file (its code map name).
    pub module: String,
    pub function: Portable,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Portable {
    /// The module's top-level binding of this name is the function.
    Global(String),
    /// A `def` or `lambda` instantiated from the module's compiled code.
    Def(PortableDefData),
}

/// starlark::eval::PortableDef over [`PortableValue`]s (its file is the
/// module's label).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct PortableDefData {
    pub name: String,
    pub begin: u32,
    pub end: u32,
    pub function_name: String,
    pub params: Vec<(String, ParamKind)>,
    pub num_positional_only: u32,
    pub num_positional: u32,
    pub args: Option<u32>,
    pub kwargs: Option<u32>,
    pub captured: Vec<Option<PortableValue>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum ParamKind {
    Required,
    Optional,
    Defaulted(PortableValue),
    Args,
    Kwargs,
}

/// A captured variable's or default's value.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum PortableValue {
    None,
    Bool(bool),
    Int(i32),
    Str(String),
    List(Vec<PortableValue>),
    Tuple(Vec<PortableValue>),
    Dict(Vec<(PortableValue, PortableValue)>),
    File(#[serde(with = "crate::snapshot::codec::file")] File),
    Function(Box<MapperRef>),
    /// A `set`, its elements in insertion order (always inside a
    /// [`PortableValue::Shared`]: never holds a function).
    Set(Vec<PortableValue>),
    /// A `struct()`, its fields in the struct's own order.
    Struct(Vec<(String, PortableValue)>),
    /// A Starlark provider instance (crate::providers): its provider's key
    /// (`<.bzl label>%<name>`) and name, its fields sorted by name. Its
    /// creation location is not kept (see [`alloc_value`]).
    Instance {
        identity: String,
        name: String,
        fields: Vec<(String, PortableValue)>,
    },
    /// A `Label`: repository, package and name.
    Label(String, String, String),
    /// A rule's FilesToRunProvider (FullFilesToRunProvider with an
    /// executable) as a value at execution observes it
    /// (crate::runfiles::FilesToRunView): its three Files. Its identity
    /// (Bazel compares providers by identity) is its executable: the
    /// artifact of one configured target, whose provider it is; a hit
    /// allocates one provider per description ([`Modules::files_to_run`]),
    /// and planning refuses two providers with one description
    /// ([`Modules::identify`]).
    FilesToRun {
        executable: PortableFile,
        runfiles_manifest: Option<PortableFile>,
        repo_mapping_manifest: Option<PortableFile>,
    },
    /// A function-free container, shared ([`SharedValue`]).
    Shared(#[serde(with = "crate::snapshot::codec::shared_value")] SharedValue),
}

/// A File inside another portable value.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct PortableFile(#[serde(with = "crate::snapshot::codec::file")] pub File);

/// A function-free container value ([`PortableValue`]'s list, tuple, dict,
/// set, struct or provider instance) behind an `Arc`, with its contents'
/// hash: equal values are one allocation while planning describes them
/// ([`Interner`]) and within a decoded plan section, so a value captured
/// by many closures is held once, and written and allocated once per
/// section.
#[derive(Clone, Debug)]
pub(crate) struct SharedValue {
    value: Arc<PortableValue>,
    hash: u64,
}

impl SharedValue {
    pub(crate) fn new(value: PortableValue) -> Self {
        let mut hasher = crate::fast_hash::FxHasher::default();
        value.hash(&mut hasher);
        SharedValue {
            value: Arc::new(value),
            hash: hasher.finish(),
        }
    }

    pub(crate) fn value(&self) -> &Arc<PortableValue> {
        &self.value
    }

    /// The contents' hash (computed once; nested shared values contribute
    /// theirs).
    pub(crate) fn content_hash(&self) -> u64 {
        self.hash
    }
}

impl PartialEq for SharedValue {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.value, &other.value)
            || (self.hash == other.hash && *self.value == *other.value)
    }
}

impl Eq for SharedValue {}

impl Hash for SharedValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

impl PortableValue {
    /// Whether this value holds a portable function outside a shared value
    /// (shared values never hold one).
    fn holds_function(&self) -> bool {
        match self {
            PortableValue::Function(_) => true,
            PortableValue::List(items)
            | PortableValue::Tuple(items)
            | PortableValue::Set(items) => items.iter().any(PortableValue::holds_function),
            PortableValue::Dict(entries) => entries
                .iter()
                .any(|(key, value)| key.holds_function() || value.holds_function()),
            PortableValue::Struct(fields) | PortableValue::Instance { fields, .. } => {
                fields.iter().any(|(_, value)| value.holds_function())
            }
            _ => false,
        }
    }
}

/// Hash-consing of the shared values of every description one [`settle`]
/// makes; the function-free containers one top-level description met (by
/// address: they are alive while it runs), with their expanded sizes and
/// heights; and the (non-global) functions it met.
#[derive(Default)]
struct Interner {
    shared: HashSet<SharedValue>,
    met: HashMap<usize, Described>,
    functions: HashSet<usize>,
}

/// A described value, its expanded size (values counted as a tree) and
/// height (the containers and functions on its longest path down: 0 for a
/// scalar).
type Described = (PortableValue, u64, usize);

impl Interner {
    fn intern(&mut self, value: PortableValue) -> PortableValue {
        let shared = SharedValue::new(value);
        if let Some(existing) = self.shared.get(&shared) {
            return PortableValue::Shared(existing.clone());
        }
        self.shared.insert(shared.clone());
        PortableValue::Shared(shared)
    }
}

/// Loads the frozen module of a label.
type LoadModule<'a> = Box<dyn FnMut(&Label) -> Result<FrozenModule, String> + 'a>;

/// The frozen modules descriptions are taken apart against or resolved
/// in, by label (each loaded once).
struct Modules<'a> {
    load: LoadModule<'a>,
    loaded: HashMap<String, Result<FrozenModule, String>>,
    /// The shared values allocated so far, by address (each kept alive
    /// here, so its address stays its own): one frozen value per shared
    /// value, referenced by every function resolved here.
    allocated: HashMap<usize, (Arc<PortableValue>, OwnedFrozenValue)>,
    /// The process identity of the FilesToRunProvider each description
    /// met here stands for (the first one described).
    identities: HashMap<PortableValue, u64>,
    /// The process identities of the providers allocated here, with the
    /// description each stands for.
    stand_ins: HashMap<u64, PortableValue>,
    /// The provider allocated for each description (one per description,
    /// so the providers equal by identity resolve to one provider).
    files_to_run: HashMap<PortableValue, OwnedFrozenValue>,
}

impl<'a> Modules<'a> {
    fn new(load: impl FnMut(&Label) -> Result<FrozenModule, String> + 'a) -> Self {
        Self {
            load: Box::new(load),
            loaded: HashMap::new(),
            allocated: HashMap::new(),
            identities: HashMap::new(),
            stand_ins: HashMap::new(),
            files_to_run: HashMap::new(),
        }
    }

    /// Record that `description` stands for the FilesToRunProvider of
    /// process identity `identity`; an error when it stands for another
    /// one already (two providers of one executable: a hit could not tell
    /// them apart).
    fn identify(&mut self, description: &PortableValue, identity: u64) -> Result<(), String> {
        if let Some(stood_for) = self.stand_ins.get(&identity) {
            return if stood_for == description {
                Ok(())
            } else {
                Err("a FilesToRunProvider allocated for another description".to_owned())
            };
        }
        match self.identities.get(description) {
            Some(known) if *known != identity => Err(
                "two FilesToRunProviders with the same executable and manifests are captured"
                    .to_owned(),
            ),
            Some(_) => Ok(()),
            None => {
                self.identities.insert(description.clone(), identity);
                Ok(())
            }
        }
    }

    fn get(&mut self, file: &str) -> Result<FrozenModule, String> {
        if let Some(loaded) = self.loaded.get(file) {
            return loaded.clone();
        }
        let loaded = module_label(file).and_then(|label| (self.load)(&label));
        self.loaded.insert(file.to_owned(), loaded.clone());
        loaded
    }
}

/// The canonical `.bzl` label a function's code map names (BUILD-phase
/// loads parse a module under its label's string, crate::loading).
fn module_label(file: &str) -> Result<Label, String> {
    let label = Label::parse_canonical(file)
        .map_err(|_| format!("{file:?} is not the canonical label of a .bzl module"))?;
    if label.to_string() != file || !label.name.ends_with(".bzl") {
        return Err(format!(
            "{file:?} is not the canonical label of a .bzl module"
        ));
    }
    Ok(label)
}

/// Describe the frozen function `value` against `modules` (those it was
/// created by), its shared values interned in `interner`.
fn describe(
    value: FrozenValue,
    modules: &mut Modules<'_>,
    interner: &mut Interner,
) -> Result<MapperRef, String> {
    interner.met.clear();
    interner.functions.clear();
    let described = describe_function(value, modules, interner, 0, 0);
    interner.met.clear();
    interner.functions.clear();
    described.map(|(reference, _, _)| reference)
}

/// [`describe`] of a function `depth` functions deep and `nesting`
/// containers and functions down, with its expanded size and height.
fn describe_function(
    value: FrozenValue,
    modules: &mut Modules<'_>,
    interner: &mut Interner,
    depth: usize,
    nesting: usize,
) -> Result<(MapperRef, u64, usize), String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "functions captured more than {MAX_DEPTH} levels deep"
        ));
    }
    let def = PortableDef::of(value)?;
    let module = modules.get(&def.file)?;
    if !starlark::eval::def_module_is(value, &module) {
        return Err(format!(
            "function {} was not created by the module {} this invocation evaluated",
            def.name, def.file
        ));
    }
    let global = module
        .get_any_visibility(&def.name)
        .ok()
        .and_then(|(binding, _)| binding.value().unpack_frozen())
        .is_some_and(|binding| binding.to_value().ptr_eq(value.to_value()));
    let mut size = 1u64;
    let mut height = 0usize;
    let function = if global {
        // A module global resolves to the module's one binding: the same
        // function however often it is captured.
        Portable::Global(def.name)
    } else {
        // F2: Starlark compares functions by identity, and a hit
        // instantiates one function per occurrence in a description: a
        // function met twice (`struct(f = g)` and `struct(f = g)`) would
        // come back as two.
        if !interner
            .functions
            .insert(value.to_value().identity_address())
        {
            return Err(format!(
                "function {} is captured twice (a hit would make two functions of it)",
                def.name
            ));
        }
        let mut portable = |value: FrozenValue, size: &mut u64| {
            let (value, expanded, below) =
                describe_value(value.to_value(), modules, interner, depth, nesting + 1)?;
            *size = size.saturating_add(expanded);
            height = height.max(below + 1);
            Ok::<_, String>(value)
        };
        let mut params = Vec::with_capacity(def.params.len());
        for (name, kind) in def.params {
            params.push((
                name,
                match kind {
                    PortableParamKind::Required => ParamKind::Required,
                    PortableParamKind::Optional => ParamKind::Optional,
                    PortableParamKind::Defaulted(value) => {
                        ParamKind::Defaulted(portable(value, &mut size)?)
                    }
                    PortableParamKind::Args => ParamKind::Args,
                    PortableParamKind::Kwargs => ParamKind::Kwargs,
                },
            ));
        }
        let mut captured = Vec::with_capacity(def.captured.len());
        for value in def.captured {
            captured.push(match value {
                None => None,
                Some(value) => Some(portable(value, &mut size)?),
            });
        }
        Portable::Def(PortableDefData {
            name: def.name,
            begin: def.begin,
            end: def.end,
            function_name: def.function_name,
            params,
            num_positional_only: def.num_positional_only,
            num_positional: def.num_positional,
            args: def.args,
            kwargs: def.kwargs,
            captured,
        })
    };
    if size > MAX_EXPANDED {
        return Err(format!(
            "function {} captures more than {MAX_EXPANDED} values (counted as a tree)",
            value.to_value().to_repr()
        ));
    }
    Ok((
        MapperRef {
            module: def.file,
            function,
        },
        size,
        height,
    ))
}

/// The portable form of a captured or default value, its expanded size and
/// height (`depth`: functions, `nesting`: containers and functions around
/// it). A function-free container is interned ([`Interner`]); one met
/// before in this description is reused (by address: alive while the
/// description runs, so a value shared within the captured data is
/// described once) when its height fits below `nesting` — a reused value
/// is as deep as where it was first met, and every container of the
/// description counts (F1: lists of lists reused ~100 levels apart at each
/// step would otherwise nest thousands of levels within the size cap, and
/// overflow the stack of whatever walks the description).
fn describe_value(
    value: Value<'_>,
    modules: &mut Modules<'_>,
    interner: &mut Interner,
    depth: usize,
    nesting: usize,
) -> Result<Described, String> {
    if value.is_none() {
        return Ok((PortableValue::None, 1, 0));
    }
    if let Some(boolean) = value.unpack_bool() {
        return Ok((PortableValue::Bool(boolean), 1, 0));
    }
    if let Some(int) = value.unpack_i32() {
        return Ok((PortableValue::Int(int), 1, 0));
    }
    if let Some(text) = value.unpack_str() {
        return Ok((PortableValue::Str(text.to_owned()), 1, 0));
    }
    if let Some(file) = File::from_value(value) {
        return Ok((PortableValue::File(file.clone()), 1, 0));
    }
    if let Some((repository, package, name)) = crate::starlark_types::label_parts(value) {
        return Ok((
            PortableValue::Label(repository.to_owned(), package.to_owned(), name.to_owned()),
            1,
            0,
        ));
    }
    if let Some(view) = crate::runfiles::files_to_run_view(value) {
        // Only a rule's provider is one per executable: a file target's
        // (Single) is a new provider on each read, and providers without
        // an executable (Base) share every description.
        let (2, Some(executable)) = (view.kind, view.executable) else {
            return Err(
                "a captured FilesToRunProvider without an executable or of a file target has no portable form"
                    .to_owned(),
            );
        };
        let description = PortableValue::FilesToRun {
            executable: PortableFile(executable),
            runfiles_manifest: view.runfiles_manifest.map(PortableFile),
            repo_mapping_manifest: view.repo_mapping_manifest.map(PortableFile),
        };
        modules.identify(&description, view.identity)?;
        return Ok((description, 1, 0));
    }
    let too_deep = || format!("captured values nested more than {MAX_NESTING} levels deep");
    if nesting >= MAX_NESTING {
        return Err(too_deep());
    }
    let address = value.unpack_frozen().map(|_| value.identity_address());
    if let Some(met) = address.and_then(|address| interner.met.get(&address)) {
        if nesting + met.2 > MAX_NESTING {
            return Err(too_deep());
        }
        return Ok(met.clone());
    }
    let mut size = 1u64;
    let mut height = 0usize;
    let mut item = |value: Value<'_>,
                    modules: &mut Modules<'_>,
                    interner: &mut Interner,
                    size: &mut u64|
     -> Result<PortableValue, String> {
        let (value, expanded, below) =
            describe_value(value, modules, interner, depth, nesting + 1)?;
        *size = size.saturating_add(expanded);
        height = height.max(below + 1);
        Ok(value)
    };
    let container = if let Some(list) = ListRef::from_value(value) {
        let items = list
            .iter()
            .map(|value| item(value, modules, interner, &mut size))
            .collect::<Result<_, _>>()?;
        PortableValue::List(items)
    } else if let Some(tuple) = TupleRef::from_value(value) {
        let items = tuple
            .iter()
            .map(|value| item(value, modules, interner, &mut size))
            .collect::<Result<_, _>>()?;
        PortableValue::Tuple(items)
    } else if let Some(dict) = DictRef::from_value(value) {
        let mut entries = Vec::with_capacity(dict.len());
        for (key, value) in dict.iter() {
            entries.push((
                item(key, modules, interner, &mut size)?,
                item(value, modules, interner, &mut size)?,
            ));
        }
        PortableValue::Dict(entries)
    } else if let Some(set) = SetRef::unpack_value_opt(value) {
        let items = set
            .iter()
            .map(|value| item(value, modules, interner, &mut size))
            .collect::<Result<Vec<_>, _>>()?;
        if items.iter().any(PortableValue::holds_function) {
            return Err("a captured set holds a function".to_owned());
        }
        PortableValue::Set(items)
    } else if let Some(structure) = StructRef::from_value(value) {
        let mut fields = Vec::with_capacity(structure.iter().len());
        for (name, value) in structure.iter() {
            fields.push((
                name.as_str().to_owned(),
                item(value, modules, interner, &mut size)?,
            ));
        }
        PortableValue::Struct(fields)
    } else if let Some((identity, name, fields, _location)) =
        crate::providers::instance_parts(value)
    {
        let mut portable = Vec::with_capacity(fields.len());
        for (field, value) in fields {
            portable.push((field, item(value, modules, interner, &mut size)?));
        }
        PortableValue::Instance {
            identity,
            name,
            fields: portable,
        }
    } else if let Some(frozen) = value.unpack_frozen()
        && PortableDef::of(frozen).is_ok()
    {
        let (function, size, height) =
            describe_function(frozen, modules, interner, depth + 1, nesting)?;
        return Ok((PortableValue::Function(Box::new(function)), size, height));
    } else {
        return Err(format!(
            "a captured or default value of type '{}' has no portable form",
            value.get_type()
        ));
    };
    if size > MAX_EXPANDED {
        return Err(format!(
            "a captured value holds more than {MAX_EXPANDED} values (counted as a tree)"
        ));
    }
    // A container holding a function is described again where it is met
    // again (its function then is met twice: refused), so MAX_DEPTH and
    // F2's check apply to every occurrence.
    if container.holds_function() {
        return Ok((container, size, height));
    }
    let portable = interner.intern(container);
    if let Some(address) = address {
        interner
            .met
            .insert(address, (portable.clone(), size, height));
    }
    Ok((portable, size, height))
}

/// The function `reference` describes, in `modules`.
fn resolve(reference: &MapperRef, modules: &mut Modules<'_>) -> Result<OwnedFrozenValue, String> {
    let module = modules.get(&reference.module)?;
    match &reference.function {
        Portable::Global(name) => {
            let (value, _) = module
                .get_any_visibility(name)
                .map_err(|error| format!("{}: {error}", reference.module))?;
            let frozen = value.value().unpack_frozen().ok_or("an unfrozen global")?;
            PortableDef::of(frozen)?;
            Ok(value)
        }
        Portable::Def(def) => Module::with_temp_heap(|temp| {
            let heap = temp.heap();
            let mut params = Vec::with_capacity(def.params.len());
            for (name, kind) in &def.params {
                params.push((
                    name.clone(),
                    match kind {
                        ParamKind::Required => PortableParamKind::Required,
                        ParamKind::Optional => PortableParamKind::Optional,
                        ParamKind::Defaulted(value) => {
                            PortableParamKind::Defaulted(alloc_value(value, heap, modules)?)
                        }
                        ParamKind::Args => PortableParamKind::Args,
                        ParamKind::Kwargs => PortableParamKind::Kwargs,
                    },
                ));
            }
            let mut captured = Vec::with_capacity(def.captured.len());
            for value in &def.captured {
                captured.push(match value {
                    None => None,
                    Some(value) => Some(alloc_value(value, heap, modules)?),
                });
            }
            let portable = PortableDef {
                name: def.name.clone(),
                file: reference.module.clone(),
                begin: def.begin,
                end: def.end,
                function_name: def.function_name.clone(),
                params,
                num_positional_only: def.num_positional_only,
                num_positional: def.num_positional,
                args: def.args,
                kwargs: def.kwargs,
                captured,
            };
            let function = portable.instantiate(&module, &temp)?;
            temp.set("map_each", function);
            let frozen = temp
                .freeze_named(FrozenHeapName::User(Box::new(format!(
                    "map_each:{}",
                    reference.module
                ))))
                .map_err(|error| format!("cannot freeze the map_each function: {error:?}"))?;
            frozen
                .get_any_visibility("map_each")
                .map(|(value, _)| value)
                .map_err(|error| error.to_string())
        }),
    }
}

/// `value` on `heap`. A shared value is the one frozen value allocated
/// for it in `modules` ([`alloc_shared`]). A provider instance has no
/// creation location (Info.getCreationLocation: only crate::cc_features'
/// toolchain-config errors print it, an analysis-time API a `map_each`
/// running at execution cannot reach).
fn alloc_value<'v>(
    value: &PortableValue,
    heap: Heap<'v>,
    modules: &mut Modules<'_>,
) -> Result<Value<'v>, String> {
    Ok(match value {
        PortableValue::None => Value::new_none(),
        PortableValue::Bool(boolean) => Value::new_bool(*boolean),
        PortableValue::Int(int) => heap.alloc(*int),
        PortableValue::Str(text) => heap.alloc_str(text).to_value(),
        PortableValue::File(file) => crate::starlark_types::alloc_file(heap, file.clone()),
        PortableValue::Label(repository, package, name) => {
            crate::starlark_types::alloc_label_parts(heap, repository, package, name)
        }
        PortableValue::List(items) => {
            let items = items
                .iter()
                .map(|item| alloc_value(item, heap, modules))
                .collect::<Result<Vec<_>, _>>()?;
            heap.alloc(AllocList(items))
        }
        PortableValue::Tuple(items) => {
            let items = items
                .iter()
                .map(|item| alloc_value(item, heap, modules))
                .collect::<Result<Vec<_>, _>>()?;
            heap.alloc(AllocTuple(items))
        }
        PortableValue::Dict(entries) => {
            let mut pairs = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                let key = alloc_value(key, heap, modules)?;
                key.get_hashed()
                    .map_err(|_| format!("an unhashable dict key of type '{}'", key.get_type()))?;
                pairs.push((key, alloc_value(value, heap, modules)?));
            }
            heap.alloc(AllocDict(pairs))
        }
        PortableValue::Set(items) => {
            let set = alloc_set(items, modules)?;
            heap.access_owned_frozen_value(&set)
        }
        PortableValue::Struct(fields) => {
            let mut values = Vec::with_capacity(fields.len());
            for (name, value) in fields {
                values.push((name.as_str(), alloc_value(value, heap, modules)?));
            }
            let mut names = HashSet::with_capacity(values.len());
            if !values.iter().all(|(name, _)| names.insert(*name)) {
                return Err("a struct with a repeated field".to_owned());
            }
            heap.alloc(AllocStruct(values))
        }
        PortableValue::Instance {
            identity,
            name,
            fields,
        } => {
            let mut values = Vec::with_capacity(fields.len());
            for (field, value) in fields {
                values.push((field.clone(), alloc_value(value, heap, modules)?));
            }
            if !values.is_sorted_by(|a, b| a.0 < b.0) {
                return Err("a provider instance whose fields are not sorted".to_owned());
            }
            crate::providers::alloc_instance(heap, identity.clone(), name.clone(), values, None)
        }
        PortableValue::Shared(shared) => {
            let frozen = alloc_shared(shared, modules)?;
            heap.access_owned_frozen_value(&frozen)
        }
        PortableValue::FilesToRun {
            executable,
            runfiles_manifest,
            repo_mapping_manifest,
        } => {
            let frozen = match modules.files_to_run.get(value) {
                Some(frozen) => frozen.clone(),
                None => {
                    let view = crate::runfiles::FilesToRunView {
                        kind: 2,
                        executable: Some(executable.0.clone()),
                        runfiles_manifest: runfiles_manifest.clone().map(|file| file.0),
                        repo_mapping_manifest: repo_mapping_manifest.clone().map(|file| file.0),
                        identity: 0,
                    };
                    let frozen = Module::with_temp_heap(|temp| {
                        let value = crate::runfiles::alloc_files_to_run_view(temp.heap(), view)
                            .ok_or("a FilesToRunProvider of an unknown kind")?;
                        temp.set("value", value);
                        temp.freeze()
                            .map_err(|error| {
                                format!("cannot freeze a FilesToRunProvider: {error:?}")
                            })?
                            .get_any_visibility("value")
                            .map(|(value, _)| value)
                            .map_err(|error| error.to_string())
                    })?;
                    let identity = crate::runfiles::files_to_run_view(frozen.value())
                        .ok_or("not a FilesToRunProvider")?
                        .identity;
                    // The new provider stands for the described one here.
                    modules.stand_ins.insert(identity, value.clone());
                    modules.files_to_run.insert(value.clone(), frozen.clone());
                    frozen
                }
            };
            heap.access_owned_frozen_value(&frozen)
        }
        PortableValue::Function(reference) => {
            let function = resolve(reference, modules)?;
            heap.access_owned_frozen_value(&function)
        }
    })
}

/// The frozen value of `shared`, allocated once per [`Modules`] on a heap
/// of its own (frozen like the captured value it describes).
fn alloc_shared(
    shared: &SharedValue,
    modules: &mut Modules<'_>,
) -> Result<OwnedFrozenValue, String> {
    let address = Arc::as_ptr(shared.value()) as usize;
    if let Some((_, frozen)) = modules.allocated.get(&address) {
        return Ok(frozen.clone());
    }
    let frozen = match &**shared.value() {
        PortableValue::Set(items) => alloc_set(items, modules)?,
        value => Module::with_temp_heap(|temp| {
            let value = alloc_value(value, temp.heap(), modules)?;
            temp.set("value", value);
            temp.freeze_named(FrozenHeapName::User(Box::new("map_each value".to_owned())))
                .map_err(|error| format!("cannot freeze a captured value: {error:?}"))?
                .get_any_visibility("value")
                .map(|(value, _)| value)
                .map_err(|error| error.to_string())
        })?,
    };
    modules
        .allocated
        .insert(address, (shared.value().clone(), frozen.clone()));
    Ok(frozen)
}

/// A frozen `set` of `items` in this order (Starlark's `set()`: the
/// interpreter has no other constructor for it).
fn alloc_set(
    items: &[PortableValue],
    modules: &mut Modules<'_>,
) -> Result<OwnedFrozenValue, String> {
    use starlark::environment::{GlobalsBuilder, LibraryExtension};
    use starlark::eval::Evaluator;
    use starlark::syntax::{AstModule, Dialect};
    Module::with_temp_heap(|temp| {
        let items = items
            .iter()
            .map(|item| alloc_value(item, temp.heap(), modules))
            .collect::<Result<Vec<_>, _>>()?;
        temp.set("items", temp.heap().alloc(AllocList(items)));
        {
            let mut eval = Evaluator::new(&temp);
            let globals = GlobalsBuilder::extended_by(&[LibraryExtension::SetType]).build();
            let ast = AstModule::parse(
                "map_each_set.star",
                "value = set(items)\n".to_owned(),
                &Dialect::Standard,
            )
            .map_err(|error| error.to_string())?;
            eval.eval_module(ast, &globals)
                .map_err(|error| format!("cannot allocate a captured set: {error}"))?;
        }
        temp.freeze_named(FrozenHeapName::User(Box::new("map_each set".to_owned())))
            .map_err(|error| format!("cannot freeze a captured set: {error:?}"))?
            .get_any_visibility("value")
            .map(|(value, _)| value)
            .map_err(|error| error.to_string())
    })
}

/// Every module label a description loads.
fn module_labels(reference: &MapperRef, labels: &mut Vec<String>) {
    fn value_labels(value: &PortableValue, labels: &mut Vec<String>) {
        match value {
            PortableValue::List(items) | PortableValue::Tuple(items) => {
                items.iter().for_each(|item| value_labels(item, labels));
            }
            PortableValue::Dict(entries) => entries.iter().for_each(|(key, value)| {
                value_labels(key, labels);
                value_labels(value, labels);
            }),
            PortableValue::Function(reference) => module_labels(reference, labels),
            // Sets and shared values hold no function; structs and
            // provider instances only inside a shared value when they hold
            // none.
            PortableValue::Struct(fields) | PortableValue::Instance { fields, .. } => {
                fields
                    .iter()
                    .for_each(|(_, value)| value_labels(value, labels));
            }
            _ => {}
        }
    }
    if !labels.contains(&reference.module) {
        labels.push(reference.module.clone());
    }
    if let Portable::Def(def) = &reference.function {
        for (_, kind) in &def.params {
            if let ParamKind::Defaulted(value) = kind {
                value_labels(value, labels);
            }
        }
        for value in def.captured.iter().flatten() {
            value_labels(value, labels);
        }
    }
}

/// The request's deferred `map_each` mappers with their actions' ids, in
/// plan order.
fn mappers(request: &PlannedRequest) -> Vec<(&str, &Mapper)> {
    let mut mappers = Vec::new();
    for node in &request.nodes {
        if let Some(deferred) = &node.deferred {
            for mapper in deferred.mappers() {
                mappers.push((node.action.id.as_str(), mapper));
            }
        }
    }
    mappers
}

/// A repository set pinned to `tables` (as a hit's replay builds it).
fn pinned_set(
    tables: crate::snapshot::replay::PinnedTables,
    options: crate::module_graph::ResolverOptions,
    environment: crate::repository_environment::Snapshot,
    downloads_enabled: bool,
) -> Arc<RepositorySet> {
    Arc::new(RepositorySet::pinned(
        tables,
        options,
        environment,
        downloads_enabled,
    ))
}

/// What [`settle`] did (EXPLAIN and `PERF-SNAPSHOT map_each`).
#[derive(Debug, Default)]
pub(crate) struct Settled {
    pub mappers: usize,
    pub portable: usize,
    pub modules: usize,
    /// The first unportable mapper's action and reason.
    pub first_reason: Option<(String, String)>,
    pub elapsed: Duration,
}

/// Give every deferred `map_each` of `request` its portable description
/// once the checks of the module doc (1–3) pass, so the request encodes;
/// a mapper that fails any keeps none (the plan's `map-each-deferred`
/// blocker). Runs at the end of planning, inside the recording window,
/// only while the analysis snapshot records for replay (its pinned tables
/// carry what the hit needs); nothing to do without deferred mappers.
pub(crate) fn settle(request: &PlannedRequest, repositories: &Arc<RepositorySet>) -> Settled {
    let started = Instant::now();
    let mappers = mappers(request);
    let mut settled = Settled {
        mappers: mappers.len(),
        ..Settled::default()
    };
    if mappers.is_empty() {
        return settled;
    }
    let capture = crate::snapshot::replay::global();
    let fail = |settled: &mut Settled, id: &str, reason: String| {
        if settled.first_reason.is_none() {
            settled.first_reason = Some((id.to_owned(), reason));
        }
    };
    let Some(capture) = capture.filter(|_| repositories.note_replay_context()) else {
        fail(
            &mut settled,
            mappers[0].0,
            "the analysis snapshot does not record this run".to_owned(),
        );
        settled.elapsed = started.elapsed();
        return settled;
    };
    // 1, 2: described against the modules this invocation evaluated, and
    // instantiated there again to the same code and description.
    let mut analysis = Modules::new(|label: &Label| {
        repositories
            .build_bzl_cache()
            .module(label)
            .ok_or_else(|| format!("{label} is not a module this invocation's BUILD files loaded"))
    });
    let mut interner = Interner::default();
    let mut candidates: Vec<(&str, &Mapper, Arc<MapperRef>)> = Vec::new();
    let mut described: HashMap<MapperRef, Arc<MapperRef>> = HashMap::new();
    for (id, mapper) in &mappers {
        let checked = (|| {
            let function = mapper.function()?;
            let frozen = function
                .value()
                .unpack_frozen()
                .ok_or("an unfrozen map_each function")?;
            let reference = describe(frozen, &mut analysis, &mut interner)?;
            let again = resolve(&reference, &mut analysis)?;
            let again_frozen = again
                .value()
                .unpack_frozen()
                .ok_or("an unfrozen function")?;
            if !starlark::eval::def_same_code(frozen, again_frozen)
                || describe(again_frozen, &mut analysis, &mut interner)? != reference
            {
                return Err(format!(
                    "the description of {} does not instantiate to the same function",
                    reference.module
                ));
            }
            Ok::<_, String>(reference)
        })();
        match checked {
            Ok(reference) => {
                let shared = described
                    .entry(reference.clone())
                    .or_insert_with(|| Arc::new(reference))
                    .clone();
                candidates.push((id, mapper, shared));
            }
            Err(reason) => fail(&mut settled, id, reason),
        }
    }
    drop(analysis);
    // 3: the modules load again — pinning the lookups, then against the
    // pinned set as a hit loads them — and every description resolves
    // there to itself.
    let mut labels = Vec::new();
    for reference in described.values() {
        module_labels(reference, &mut labels);
    }
    labels.sort();
    settled.modules = labels.len();
    let mut pin_failures: BTreeMap<String, String> = BTreeMap::new();
    for file in &labels {
        let pinned = module_label(file).and_then(|label| {
            let _scope = crate::snapshot::replay::scope();
            crate::loading::load_build_module_private(repositories.clone(), &label)
        });
        if let Err(error) = pinned {
            pin_failures.insert(file.clone(), error);
        }
    }
    let hit_set = match (capture.tables(), capture.context()) {
        (Some(tables), Some(context)) => Some(pinned_set(
            tables,
            context.options.clone(),
            context.environment.fresh(),
            context.downloads_enabled,
        )),
        _ => None,
    };
    let mut hit_modules = Modules::new(|label: &Label| match &hit_set {
        Some(set) => crate::loading::load_build_module_private(set.clone(), label),
        None => Err("the replay capture has no pinned tables".to_owned()),
    });
    let mut verdicts: HashMap<*const MapperRef, Result<(), String>> = HashMap::new();
    for (id, mapper, reference) in candidates {
        let verdict = verdicts
            .entry(Arc::as_ptr(&reference))
            .or_insert_with(|| {
                let mut labels = Vec::new();
                module_labels(&reference, &mut labels);
                if let Some((file, error)) = labels
                    .iter()
                    .find_map(|file| pin_failures.get(file).map(|error| (file, error)))
                {
                    return Err(format!("{file} does not load again: {error}"));
                }
                let resolved = resolve(&reference, &mut hit_modules)
                    .map_err(|error| format!("as a hit loads it: {error}"))?;
                let frozen = resolved
                    .value()
                    .unpack_frozen()
                    .ok_or("an unfrozen function")?;
                if describe(frozen, &mut hit_modules, &mut interner)? != *reference {
                    return Err(format!(
                        "the description of {} resolves to another function as a hit loads it",
                        reference.module
                    ));
                }
                Ok(())
            })
            .clone();
        match verdict {
            Ok(()) => {
                mapper.set_portable(reference);
                settled.portable += 1;
            }
            Err(reason) => fail(&mut settled, id, reason),
        }
    }
    settled.elapsed = started.elapsed();
    settled
}

/// What [`resolve_request`] did.
#[derive(Debug, Default)]
pub(crate) struct Resolved {
    pub mappers: usize,
    pub functions: usize,
    pub modules: usize,
    pub elapsed: Duration,
}

/// Resolve every decoded `map_each` of `request` (a snapshot hit): each
/// defining module loaded once against a repository set pinned to the
/// snapshot's tables with this command's options and environment, each
/// description instantiated there. Any failure is the hit's miss.
pub(crate) fn resolve_request(
    request: &PlannedRequest,
    tables: Option<&crate::snapshot::replay::PinnedTables>,
    replay: &crate::snapshot::hit::ReplayInputs,
) -> Result<Resolved, String> {
    let started = Instant::now();
    let mappers = mappers(request);
    let mut resolved = Resolved {
        mappers: mappers.len(),
        ..Resolved::default()
    };
    if mappers.is_empty() {
        return Ok(resolved);
    }
    let tables = tables.ok_or("map_each functions without pinned tables")?;
    let set = pinned_set(
        tables.clone(),
        replay.options.clone(),
        crate::repository_environment::Snapshot::with_reader(Arc::new(
            crate::repository_environment::FixedReader::new(replay.environment.iter().cloned()),
        )),
        replay.downloads_enabled,
    );
    let mut modules =
        Modules::new(|label: &Label| crate::loading::load_build_module_private(set.clone(), label));
    let mut functions: HashMap<&MapperRef, OwnedFrozenValue> = HashMap::new();
    for (id, mapper) in mappers {
        let reference = mapper
            .portable()
            .ok_or_else(|| format!("action '{id}': a map_each without a description"))?;
        let function = match functions.get(&**reference) {
            Some(function) => function.clone(),
            None => {
                let function = resolve(reference, &mut modules).map_err(|error| {
                    format!("action '{id}': its map_each does not resolve: {error}")
                })?;
                functions.insert(reference, function.clone());
                function
            }
        };
        mapper.resolve(function)?;
    }
    resolved.functions = functions.len();
    resolved.modules = modules.loaded.len();
    resolved.elapsed = started.elapsed();
    Ok(resolved)
}

/// The functions of `request`'s mappers in plan order (the round-trip
/// switch's hand-over: [`fill_decoded`] gives them to the decoded request).
pub(crate) fn functions(request: &PlannedRequest) -> Vec<Option<OwnedFrozenValue>> {
    mappers(request)
        .into_iter()
        .map(|(_, mapper)| mapper.function().ok().cloned())
        .collect()
}

/// Resolve a decoded request's mappers with the planned request's
/// functions ([`functions`], the same plan order).
pub(crate) fn fill_decoded(
    request: &PlannedRequest,
    functions: Vec<Option<OwnedFrozenValue>>,
) -> Result<(), String> {
    let mappers = mappers(request);
    if mappers.len() != functions.len() {
        return Err("internal error: the decoded request has other map_each functions".to_owned());
    }
    for ((_, mapper), function) in mappers.into_iter().zip(functions) {
        if let Some(function) = function {
            mapper.resolve(function)?;
        }
    }
    Ok(())
}

/// EXPLAIN names the first unportable `map_each` and why; `BAZEL_RS_TIMING`
/// prints `PERF-SNAPSHOT map_each settle ...`.
pub(crate) fn report_settled(settled: &Settled) {
    if settled.mappers == 0 {
        return;
    }
    if crate::snapshot::explain()
        && let Some((id, reason)) = &settled.first_reason
    {
        crate::observed_fs::diag(&format!(
            "map_each of action '{id}' is not portable ({} of {} portable): {reason}",
            settled.portable, settled.mappers
        ));
    }
    if crate::diagnostic_switch(std::env::var_os("BAZEL_RS_TIMING")) {
        crate::snapshot::diag::line_fmt(format_args!(
            "PERF-SNAPSHOT map_each settle mappers={} portable={} modules={} ms={:.3}",
            settled.mappers,
            settled.portable,
            settled.modules,
            settled.elapsed.as_secs_f64() * 1000.0
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starlark::eval::Evaluator;
    use starlark::syntax::{AstModule, Dialect};

    const LABEL: &str = "//pkg:defs.bzl";

    const SOURCE: &str = r#"
_TPL = "%s|%s|%s"

def top(f):
    return "top:" + f

def _helper(prefix):
    return lambda f: prefix + "-" + f

def make(prefix, n):
    table = {"k": [1, (True, None)], "n": n}
    shout = _helper(prefix.upper())
    def entry(f, sep = "/", *rest, **named):
        return _TPL % (prefix, f, str(table)) + sep + shout(f)
    return entry

def make_lambda(prefix):
    return lambda f: prefix + f

def make_unportable():
    r = range(3)
    return lambda f: f + str(len(r))
"#;

    fn evaluate(source: &str) -> FrozenModule {
        let ast = AstModule::parse(LABEL, source.to_owned(), &Dialect::Standard).unwrap();
        Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            let globals = starlark::environment::GlobalsBuilder::extended_by(&[
                starlark::environment::LibraryExtension::StructType,
                starlark::environment::LibraryExtension::SetType,
            ])
            .build();
            eval.eval_module(ast, &globals).unwrap();
            drop(eval);
            module.freeze().unwrap()
        })
    }

    /// Call `function` of `module` with `arguments` (strings and ints) and
    /// freeze the result.
    fn call(module: &FrozenModule, function: &str, arguments: &[&str]) -> OwnedFrozenValue {
        let function = module.get(function).unwrap();
        Module::with_temp_heap(|temp| {
            let mut eval = Evaluator::new(&temp);
            let arguments: Vec<Value> = arguments
                .iter()
                .map(|argument| match argument.parse::<i32>() {
                    Ok(int) => temp.heap().alloc(int),
                    Err(_) => temp.heap().alloc_str(argument).to_value(),
                })
                .collect();
            let function = temp.heap().access_owned_frozen_value(&function);
            let result = eval.eval_function(function, &arguments, &[]).unwrap();
            drop(eval);
            temp.set("result", result);
            temp.freeze().unwrap().get("result").unwrap()
        })
    }

    fn apply(function: &OwnedFrozenValue, argument: &str) -> String {
        Module::with_temp_heap(|temp| {
            let mut eval = Evaluator::new(&temp);
            let argument = temp.heap().alloc_str(argument).to_value();
            let function = temp.heap().access_owned_frozen_value(function);
            eval.eval_function(function, &[argument], &[])
                .unwrap()
                .unpack_str()
                .unwrap()
                .to_owned()
        })
    }

    fn modules(module: FrozenModule) -> Modules<'static> {
        Modules::new(move |label: &Label| {
            assert_eq!(label.to_string(), LABEL);
            Ok(module.clone())
        })
    }

    fn frozen(value: &OwnedFrozenValue) -> FrozenValue {
        value.value().unpack_frozen().unwrap()
    }

    /// A closure, a lambda and a top-level function, described against the
    /// module that created them, resolve in another evaluation of the same
    /// source to functions with the same results and descriptions.
    #[test]
    fn descriptions_resolve_to_the_same_functions_in_another_evaluation() {
        let first = evaluate(SOURCE);
        let second = evaluate(SOURCE);
        let mut created = modules(first.clone());
        let mut loaded = modules(second.clone());
        let cases = [
            call(&first, "make", &["pre", "-3"]),
            call(&first, "make_lambda", &["pre"]),
            first.get("top").unwrap(),
        ];
        for original in &cases {
            let reference =
                describe(frozen(original), &mut created, &mut Interner::default()).unwrap();
            let resolved = resolve(&reference, &mut loaded).unwrap();
            assert_eq!(apply(original, "x"), apply(&resolved, "x"));
            assert!(!starlark::eval::def_same_code(
                frozen(original),
                frozen(&resolved)
            ));
            assert_eq!(
                describe(frozen(&resolved), &mut loaded, &mut Interner::default()).unwrap(),
                reference
            );
            // In the creating module: the same code.
            let again = resolve(&reference, &mut created).unwrap();
            assert!(starlark::eval::def_same_code(
                frozen(original),
                frozen(&again)
            ));
        }
        let closure = describe(frozen(&cases[0]), &mut created, &mut Interner::default()).unwrap();
        let Portable::Def(def) = &closure.function else {
            panic!("{closure:?}")
        };
        assert_eq!(def.name, "entry");
        assert_eq!(
            def.params[1],
            (
                "sep".to_owned(),
                ParamKind::Defaulted(PortableValue::Str("/".into()))
            )
        );
        assert_eq!(def.args, Some(2));
        assert_eq!(def.kwargs, Some(3));
        assert!(
            def.captured
                .iter()
                .flatten()
                .any(|value| matches!(value, PortableValue::Function(_)))
        );
        assert_eq!(
            apply(&cases[0], "x"),
            "pre|x|{\"k\": [1, (True, None)], \"n\": -3}/PRE-x"
        );
        assert_eq!(
            describe(frozen(&cases[2]), &mut created, &mut Interner::default())
                .unwrap()
                .function,
            Portable::Global("top".into())
        );
        // The encoding round-trips.
        let bytes = postcard::to_stdvec(&closure).unwrap();
        assert_eq!(postcard::from_bytes::<MapperRef>(&bytes).unwrap(), closure);
    }

    /// No portable form: a captured range; a function of another module
    /// than the one the description names; code that moved.
    #[test]
    fn unportable_functions_and_moved_code_are_refused() {
        let first = evaluate(SOURCE);
        let error = describe(
            frozen(&call(&first, "make_unportable", &[])),
            &mut modules(first.clone()),
            &mut Interner::default(),
        )
        .unwrap_err();
        assert!(error.contains("'range'"), "{error}");
        let other = evaluate(SOURCE);
        let error = describe(
            frozen(&call(&first, "make_lambda", &["p"])),
            &mut modules(other),
            &mut Interner::default(),
        )
        .unwrap_err();
        assert!(error.contains("was not created by the module"), "{error}");
        let reference = describe(
            frozen(&call(&first, "make_lambda", &["p"])),
            &mut modules(first.clone()),
            &mut Interner::default(),
        )
        .unwrap();
        let moved = evaluate(&format!("# moved\n{SOURCE}"));
        let error = resolve(&reference, &mut modules(moved)).unwrap_err();
        assert!(error.contains("compiled no function lambda"), "{error}");
    }

    const CAPTURING: &str = r#"
def make(plan, label):
    codecs = {"x": struct(ext = ".tar", level = 9, nested = (struct(z = [1, None]),))}
    groups = set(["b", "a"])
    pkg = lambda f: "|".join([plan.owner, f, plan.codecs["x"].ext, str(sorted(groups)), str(label), str(plan.codecs), str(type(plan)), str(plan.tool == plan.tool_again), str(plan.tool == plan.other_tool), str(plan.tool.executable), str(plan.tool)])
    def other(f, d = codecs):
        return d["x"].ext + f + repr(d) + str(plan == plan) + str(label.name)
    return [pkg, other, codecs]
"#;

    /// `make(plan, label)` of CAPTURING with a provider instance `plan`
    /// (its `codecs` field a dict of structs) and a Label: the two closures
    /// and the codecs dict, frozen.
    fn capturing(
        module: &FrozenModule,
        other_executable: &str,
    ) -> (OwnedFrozenValue, OwnedFrozenValue) {
        let function = module.get("make").unwrap();
        Module::with_temp_heap(|temp| {
            let heap = temp.heap();
            let mut eval = Evaluator::new(&temp);
            let codecs = heap.alloc(AllocDict([(
                heap.alloc_str("x").to_value(),
                heap.alloc(AllocStruct([("ext", heap.alloc_str(".zst").to_value())])),
            )]));
            let tool = |name: &str| {
                let file = File::new(crate::starlark_types::FileData {
                    path: format!("bazel-out/k8-fastbuild/bin/pkg/{name}"),
                    short_path: format!("pkg/{name}"),
                    owner: format!("//pkg:{name}").into(),
                    is_source: false,
                    is_directory: false,
                    is_symlink: false,
                });
                crate::runfiles::alloc_files_to_run_view(
                    heap,
                    crate::runfiles::FilesToRunView {
                        kind: 2,
                        executable: Some(file),
                        runfiles_manifest: None,
                        repo_mapping_manifest: None,
                        identity: 0,
                    },
                )
                .unwrap()
            };
            let (one, other) = (tool("tool"), tool(other_executable));
            let plan = crate::providers::alloc_instance(
                heap,
                "//pkg:defs.bzl%PlanInfo".to_owned(),
                "PlanInfo".to_owned(),
                vec![
                    ("codecs".to_owned(), codecs),
                    ("other_tool".to_owned(), other),
                    ("owner".to_owned(), heap.alloc_str("0").to_value()),
                    ("tool".to_owned(), one),
                    ("tool_again".to_owned(), one),
                ],
                None,
            );
            let label = crate::starlark_types::alloc_label_parts(heap, "", "pkg", "t");
            let function = heap.access_owned_frozen_value(&function);
            let result = eval.eval_function(function, &[plan, label], &[]).unwrap();
            drop(eval);
            let list = ListRef::from_value(result).unwrap();
            temp.set("pkg", list[0]);
            temp.set("other", list[1]);
            let frozen = temp.freeze().unwrap();
            (frozen.get("pkg").unwrap(), frozen.get("other").unwrap())
        })
    }

    /// P8: closures capturing a provider instance holding structs, a set,
    /// a Label and a dict default: described with one interner they share
    /// the captured values; resolved in another evaluation they give the
    /// same results and descriptions, each shared value allocated once.
    #[test]
    fn structs_provider_instances_sets_and_labels_are_portable_and_shared() {
        let first = evaluate(CAPTURING);
        let second = evaluate(CAPTURING);
        let (pkg, other) = capturing(&first, "other");
        let mut created = modules(first.clone());
        let mut interner = Interner::default();
        let pkg_ref = describe(frozen(&pkg), &mut created, &mut interner).unwrap();
        let other_ref = describe(frozen(&other), &mut created, &mut interner).unwrap();
        let captured = |reference: &MapperRef| match &reference.function {
            Portable::Def(def) => def.clone(),
            other => panic!("{other:?}"),
        };
        let plan_of = |def: &PortableDefData| {
            def.captured
                .iter()
                .flatten()
                .find_map(|value| match value {
                    PortableValue::Shared(shared)
                        if matches!(&**shared.value(), PortableValue::Instance { .. }) =>
                    {
                        Some(shared.clone())
                    }
                    _ => None,
                })
                .unwrap()
        };
        let (pkg_def, other_def) = (captured(&pkg_ref), captured(&other_ref));
        // The one captured provider instance: one value in both descriptions.
        assert!(Arc::ptr_eq(
            plan_of(&pkg_def).value(),
            plan_of(&other_def).value()
        ));
        let plan = plan_of(&pkg_def);
        let PortableValue::Instance {
            identity,
            name,
            fields,
        } = &**plan.value()
        else {
            unreachable!()
        };
        assert_eq!(
            (identity.as_str(), name.as_str()),
            ("//pkg:defs.bzl%PlanInfo", "PlanInfo")
        );
        assert_eq!(
            fields
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["codecs", "other_tool", "owner", "tool", "tool_again"]
        );
        // One provider twice: one description; another provider (another
        // executable): another description.
        let field = |name: &str| &fields.iter().find(|(field, _)| field == name).unwrap().1;
        assert!(matches!(field("tool"), PortableValue::FilesToRun { .. }));
        assert_eq!(field("tool"), field("tool_again"));
        assert_ne!(field("tool"), field("other_tool"));
        assert!(pkg_def.captured.iter().flatten().any(|value| matches!(
            value,
            PortableValue::Shared(shared) if matches!(&**shared.value(), PortableValue::Set(items) if items == &[PortableValue::Str("b".into()), PortableValue::Str("a".into())])
        )));
        assert!(
            pkg_def.captured.iter().flatten().any(
                |value| *value == PortableValue::Label(String::new(), "pkg".into(), "t".into())
            )
        );
        let ParamKind::Defaulted(PortableValue::Shared(codecs)) = &other_def.params[1].1 else {
            panic!("{:?}", other_def.params)
        };
        assert!(matches!(&**codecs.value(), PortableValue::Dict(_)));
        // Resolved in another evaluation: the same results and descriptions.
        let mut loaded = modules(second.clone());
        for (original, reference) in [(&pkg, &pkg_ref), (&other, &other_ref)] {
            let resolved = resolve(reference, &mut loaded).unwrap();
            assert_eq!(apply(original, "f"), apply(&resolved, "f"));
            assert_eq!(
                describe(frozen(&resolved), &mut loaded, &mut Interner::default()).unwrap(),
                *reference
            );
        }
        assert_eq!(
            apply(&pkg, "f"),
            "0|f|.zst|[\"a\", \"b\"]|@@//pkg:t|{\"x\": struct(ext = \".zst\")}|struct|True|False|<generated file pkg/tool>|<unknown object com.google.devtools.build.lib.analysis.FilesToRunProvider$FullFilesToRunProvider>"
        );
        assert_eq!(
            apply(&other, "f"),
            ".tarf{\"x\": struct(ext = \".tar\", level = 9, nested = (struct(z = [1, None]),))}Truet"
        );
        // Each shared value allocated once for both functions: the
        // instance, its dict and struct, the set, the default dict, its
        // struct, tuple, inner struct and list.
        assert_eq!(loaded.allocated.len(), 9, "{:?}", loaded.allocated.keys());
        assert_eq!(loaded.files_to_run.len(), 2);
        // The encoding round-trips (outside a plan section: written whole).
        let bytes = postcard::to_stdvec(&pkg_ref).unwrap();
        assert_eq!(postcard::from_bytes::<MapperRef>(&bytes).unwrap(), pkg_ref);
    }

    /// A struct holding a range, a captured value nested too deep and two
    /// FilesToRunProviders of one executable have no portable form.
    #[test]
    fn unportable_captures_are_refused() {
        let first = evaluate(CAPTURING);
        let (pkg, _) = capturing(&first, "tool");
        let error = describe(
            frozen(&pkg),
            &mut modules(first.clone()),
            &mut Interner::default(),
        )
        .unwrap_err();
        assert!(error.contains("the same executable"), "{error}");
        let module = evaluate(
            r#"
def deep():
    v = []
    for _ in range(200):
        v = [v]
    return lambda f: f + str(len(v))

def struct_of_range():
    s = struct(a = struct(r = range(3)))
    return lambda f: f + str(s)
"#,
        );
        let error = describe(
            frozen(&call(&module, "deep", &[])),
            &mut modules(module.clone()),
            &mut Interner::default(),
        )
        .unwrap_err();
        assert!(error.contains("nested more than"), "{error}");
        let error = describe(
            frozen(&call(&module, "struct_of_range", &[])),
            &mut modules(module.clone()),
            &mut Interner::default(),
        )
        .unwrap_err();
        assert!(error.contains("'range'"), "{error}");
    }

    const REUSED: &str = r#"
def _chain(depth):
    # Item k wraps `depth` new lists around item k - 1: within the size
    # cap, but ~depth * 130 levels deep.
    items = [[]]
    for _ in range(130):
        w = items[-1]
        for _ in range(depth):
            w = [w]
        items.append(w)
    return items

def reused(depth):
    items = _chain(depth)
    return lambda f: f + str(len(items))

def reused_in_function(depth):
    items = _chain(depth)
    inner = lambda: len(items)
    return lambda f: f + str(inner())

def shallow_shared():
    leaf = struct(a = [1, 2])
    pair = [leaf, leaf]
    return lambda f: f + str(pair) + str(leaf)

def _g(f):
    return f

def twice():
    g = lambda f: f
    a = struct(f = g)
    b = struct(f = g)
    return lambda f: str(a == b) + f

def nested_twice():
    g = lambda f: f
    h = lambda f: g(f)
    return lambda f: g(h(f))

def global_twice():
    a = struct(f = _g)
    b = struct(f = _g)
    return lambda f: str(a == b) + f
"#;

    /// F1: a value met again counts its height where it is met again: a
    /// list reused ~100 levels below each previous use (13,000 levels
    /// within the size cap) is refused cleanly — also below a function —,
    /// while a value shared at a shallow depth still describes once.
    #[test]
    fn reused_values_count_their_height_where_they_are_met_again() {
        let module = evaluate(REUSED);
        for (function, depth) in [
            ("reused", "100"),
            ("reused", "2"),
            ("reused_in_function", "100"),
        ] {
            let error = describe(
                frozen(&call(&module, function, &[depth])),
                &mut modules(module.clone()),
                &mut Interner::default(),
            )
            .unwrap_err();
            assert!(
                error.contains("nested more than 128 levels"),
                "{function}: {error}"
            );
        }
        // 130 items each 0 lists deeper than the last: 2 levels.
        describe(
            frozen(&call(&module, "reused", &["0"])),
            &mut modules(module.clone()),
            &mut Interner::default(),
        )
        .unwrap();
        let mut interner = Interner::default();
        let reference = describe(
            frozen(&call(&module, "shallow_shared", &[])),
            &mut modules(module.clone()),
            &mut interner,
        )
        .unwrap();
        let Portable::Def(def) = &reference.function else {
            panic!("{reference:?}")
        };
        let shared = def
            .captured
            .iter()
            .flatten()
            .filter_map(|value| match value {
                PortableValue::Shared(shared) => Some(shared.value().clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let PortableValue::List(pair) = &*shared
            .iter()
            .find(|value| matches!(&***value, PortableValue::List(_)))
            .unwrap()
            .clone()
        else {
            unreachable!()
        };
        let leaf = shared
            .iter()
            .find(|value| matches!(&***value, PortableValue::Struct(_)))
            .unwrap();
        for item in pair {
            let PortableValue::Shared(item) = item else {
                panic!("{item:?}")
            };
            assert!(Arc::ptr_eq(item.value(), leaf));
        }
    }

    /// F2: a function met twice in one description is refused (a hit would
    /// instantiate it twice: `a == b` would turn False); a module global
    /// resolves to its one binding, so it may be met twice.
    #[test]
    fn a_function_captured_twice_is_refused_unless_global() {
        let module = evaluate(REUSED);
        for function in ["twice", "nested_twice"] {
            let error = describe(
                frozen(&call(&module, function, &[])),
                &mut modules(module.clone()),
                &mut Interner::default(),
            )
            .unwrap_err();
            assert!(error.contains("is captured twice"), "{function}: {error}");
        }
        let mut created = modules(module.clone());
        let original = call(&module, "global_twice", &[]);
        let reference =
            describe(frozen(&original), &mut created, &mut Interner::default()).unwrap();
        let resolved = resolve(&reference, &mut modules(evaluate(REUSED))).unwrap();
        assert_eq!(apply(&original, "x"), "Truex");
        assert_eq!(apply(&resolved, "x"), "Truex");
    }
}
