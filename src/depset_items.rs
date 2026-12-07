//! Depset elements beyond the owned scalar kinds (N49): immutable `struct()`
//! values and Starlark provider instances, and the immutable values they may
//! hold (None, depsets, configured targets, runfiles, global functions).
//!
//! Pinned source: `/tmp/opencode/bazel-9.3-reference` (e89755b, Release 9.3.0).
//! Paths below are relative to `src/main/java/`.
//!
//! Native depsets are owned Rust data (a shared DAG, crate::starlark_types),
//! so an element is **snapshotted** when the depset is created and allocated
//! anew by `to_list()`: Bazel keeps the element object, but every element
//! Bazel accepts is immutable (Depset.checkElement with the strict
//! `--incompatible_always_check_depset_elements`,
//! com/google/devtools/build/lib/collect/nestedset/Depset.java:125-152), so a
//! snapshot is observably the same value: equal (StructImpl.equals,
//! com/google/devtools/build/lib/packages/StructImpl.java:97-132), with the
//! same fields, repr and type. Values whose identity Bazel compares (depsets
//! by their NestedSet, targets, runfiles, functions) keep it through shared
//! native handles. N49b: a frozen list or dict inside an element is an owned
//! snapshot too (StarlarkList.equals element-wise and never equal to a tuple,
//! net/starlark/java/eval/StarlarkList.java:244-252; Dict by contents,
//! Dict.java:203-211) and is re-allocated **frozen** by `to_list()`
//! ([`alloc_frozen_container`]). A value that is immutable in Bazel but has no
//! owned native form (a frozen set, a closure, other built-in objects) fails
//! explicitly.
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use allocative::Allocative;
use anyhow::bail;
use starlark::collections::SmallMap;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::values::dict::{Dict, DictRef};
use starlark::values::list::{AllocList, ListRef};
use starlark::values::structs::StructRef;
use starlark::values::tuple::TupleRef;
use starlark::values::{Heap, OwnedFrozenValue, Value};

use crate::interner::IStr;
use crate::starlark_types::{Depset, File, Item, SymlinkEntry, Target};

/// Nesting bound of snapshotted values (tuples and structs).
const MAX_DEPTH: usize = 128;

/// An immutable struct or provider instance (StarlarkInfo).
#[derive(Clone, Debug, Allocative)]
pub(crate) struct StructItem {
    /// `None` for `struct()` (StructProvider.STRUCT); the provider key and
    /// display name of a Starlark provider instance. Interned, like the
    /// field names: a build has few distinct ones (mem3).
    pub provider: Option<(IStr, IStr)>,
    /// Sorted by field name (StarlarkInfo tables are sorted by key).
    pub fields: Box<[(IStr, Item)]>,
    /// Info.getCreationLocation of a provider instance; never compared.
    #[allocative(skip)]
    pub location: Option<starlark::codemap::FileSpan>,
    /// The element as a value, allocated once on its own frozen heap
    /// ([`StructItem::alloc`]); never compared.
    #[allocative(skip)]
    pub frozen: std::sync::OnceLock<OwnedFrozenValue>,
    /// The element value itself, retained by the heap that evaluates it
    /// (starlark::values::RetainedValue), when a field holds a function of
    /// that evaluation, not frozen yet ([`Item::has_pending_function`]): a
    /// copy cannot live on a frozen heap of its own before that function
    /// is frozen, so [`StructItem::alloc`] gives the element object itself,
    /// as Bazel does — on that heap until its module froze, then the
    /// frozen element. Never compared.
    #[allocative(skip)]
    pub retained: Option<starlark::values::RetainedValue>,
    /// The snapshot's nesting below the element ([`item_height`]): a shared
    /// snapshot taken at one depth is checked against [`MAX_DEPTH`] again
    /// where it is reused ([`shared_frozen_struct`]). Never compared.
    #[allocative(skip)]
    pub height: u16,
}

/// How deep `item`'s snapshot nests below it, counted like [`snapshot`]'s
/// depth: a struct's fields, a tuple's, list's or dict's entries are one
/// level down; a scalar and every kind snapshotted as a handle (depsets,
/// targets, runfiles, functions) end the descent. Saturates.
fn item_height(item: &Item) -> u16 {
    let below = |children: &mut dyn Iterator<Item = &Item>| {
        children
            .map(item_height)
            .max()
            .map_or(0, |height| height.saturating_add(1))
    };
    match item {
        Item::Struct(structure) => structure.height,
        Item::Tuple(items) | Item::List(items) => below(&mut items.iter()),
        Item::Dict(dict) => below(&mut dict.0.iter().flat_map(|(key, value)| [key, value])),
        _ => 0,
    }
}

impl StructItem {
    pub(crate) fn new(
        provider: Option<(IStr, IStr)>,
        fields: Vec<(IStr, Item)>,
        location: Option<starlark::codemap::FileSpan>,
    ) -> Self {
        let height = fields
            .iter()
            .map(|(_, item)| item_height(item))
            .max()
            .map_or(0, |height| height.saturating_add(1));
        StructItem {
            height,
            provider,
            fields: fields.into_boxed_slice(),
            location,
            frozen: std::sync::OnceLock::new(),
            retained: None,
        }
    }
}

impl PartialEq for StructItem {
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider && self.fields == other.fields
    }
}

impl Eq for StructItem {}

impl PartialOrd for StructItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StructItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.provider, &self.fields).cmp(&(&other.provider, &other.fields))
    }
}

/// StructImpl.repr (packages/StructImpl.java:139-153): `struct(` and the
/// fields sorted by name as `name = repr`.
impl fmt::Display for StructItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("struct(")?;
        for (index, (name, value)) in self.fields.iter().enumerate() {
            if index != 0 {
                f.write_str(", ")?;
            }
            write!(f, "{name} = {value}")?;
        }
        f.write_str(")")
    }
}

impl StructItem {
    /// The element on `heap`: the one frozen value of this snapshot
    /// ([`StructItem::frozen`]), which every `to_list()` (and every heap)
    /// shares. Bazel returns the element object itself, immutable
    /// (StarlarkInfo; Depset.checkElement), so a shared frozen value is the
    /// same observable value as a fresh copy (same fields, repr, type and
    /// equality; its frozen list/dict fields were frozen copies already,
    /// N49b) — without a copy, and without the private frozen heaps of its
    /// containers, per call (MEM3: rules_rust's `to_list()` over transitive
    /// CrateInfo depsets held ~8 GB of such copies on ~/code).
    pub(crate) fn alloc<'v>(&self, heap: Heap<'v>) -> Value<'v> {
        if let Some(retained) = &self.retained {
            return heap.retained_value(retained).expect(RETAINED_REACH);
        }
        let frozen = self.frozen.get_or_init(|| {
            Module::with_temp_heap(|module| {
                let value = self.alloc_fresh(module.heap());
                module.set("value", value);
                module
                    .freeze()
                    .expect("freezing owned depset element values cannot fail")
                    .get("value")
                    .expect("the frozen module has the value")
            })
        });
        heap.access_owned_frozen_value(frozen)
    }

    /// A new value of the element on `heap`, which is about to be frozen:
    /// list and dict fields are allocated in place ([`alloc_freezing`]).
    fn alloc_fresh<'v>(&self, heap: Heap<'v>) -> Value<'v> {
        let fields = self
            .fields
            .iter()
            .map(|(name, value)| (name.to_string(), alloc_freezing(heap, value)))
            .collect::<Vec<_>>();
        match &self.provider {
            None => heap.alloc(starlark::values::structs::AllocStruct(fields)),
            Some((identity, name)) => crate::providers::alloc_instance(
                heap,
                identity.to_string(),
                name.to_string(),
                fields,
                self.location.clone(),
            ),
        }
    }
}

/// A frozen dict inside a depset element (N49b), in insertion order.
/// Dict.equals/hashCode compare the contents
/// (net/starlark/java/eval/Dict.java:203-211: `contents.equals`, a
/// LinkedHashMap, so order-insensitive); equality and ordering here use the
/// entries sorted by key (keys are unique).
#[derive(Clone, Debug, Allocative)]
pub(crate) struct DictItem(pub Vec<(Item, Item)>);

impl DictItem {
    fn sorted(&self) -> Vec<&(Item, Item)> {
        let mut entries = self.0.iter().collect::<Vec<_>>();
        entries.sort();
        entries
    }
}

impl PartialEq for DictItem {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.sorted() == other.sorted()
    }
}

impl Eq for DictItem {}

impl PartialOrd for DictItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DictItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sorted().cmp(&other.sorted())
    }
}

/// A frozen list or dict re-allocated from its snapshot (N49b): on a temporary
/// module's heap, frozen with it, and kept alive by `heap` — the
/// crate::ctx_surface `frozen` pattern (a value on a private frozen heap the
/// receiving heap references), through a module freeze because struct and
/// provider-instance contents have no direct frozen-heap constructor. Mutating
/// it fails with Bazel's `trying to mutate a frozen list value` (`dict`)
/// (Mutability.checkMutable, net/starlark/java/eval/Starlark.java:264).
pub(crate) fn alloc_frozen_container<'v>(heap: Heap<'v>, item: &Item) -> Value<'v> {
    // A list of strings (or none) is plain data: one frozen value per
    // distinct content (crate::frozen_share, mem3).
    if let Item::List(items) = item
        && let Some(strings) = items
            .iter()
            .map(|item| match item {
                Item::String(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Option<Vec<&str>>>()
    {
        return crate::frozen_share::string_list(heap, &strings);
    }
    let owned = Module::with_temp_heap(|module| {
        let value = alloc_freezing(module.heap(), item);
        module.set("value", value);
        module
            .freeze()
            .expect("freezing owned depset element values cannot fail")
            .get("value")
            .expect("the frozen module has the value")
    });
    heap.access_owned_frozen_value(&owned)
}

/// `item` on `heap`, a heap that is frozen before the value is used (a
/// temporary module's): a list or dict, frozen in Bazel, is allocated in
/// place — the module freeze freezes it — instead of on a private frozen
/// heap of its own ([`alloc_frozen_container`]); tuples recurse; every other
/// kind is [`Item::alloc`].
fn alloc_freezing<'v>(heap: Heap<'v>, item: &Item) -> Value<'v> {
    match item {
        Item::List(items) => heap.alloc(AllocList(
            items.iter().map(|item| alloc_freezing(heap, item)),
        )),
        Item::Dict(dict) => {
            let mut map = SmallMap::with_capacity(dict.0.len());
            for (key, value) in &dict.0 {
                let key = alloc_freezing(heap, key);
                // The snapshot of a key of a (hashable) dict re-allocates
                // a value of the same type and contents.
                let key = key
                    .get_hashed()
                    .expect("a snapshot of a dict key stays hashable");
                map.insert_hashed(key, alloc_freezing(heap, value));
            }
            heap.alloc(Dict::new(map))
        }
        Item::Tuple(items) => heap.alloc(starlark::values::tuple::AllocTuple(
            items.iter().map(|item| alloc_freezing(heap, item)),
        )),
        _ => item.alloc(heap),
    }
}

/// A depset as a value: Depset.equals delegates to NestedSet's identity
/// (collect/nestedset/Depset.java:552-562; NestedSet has no equals
/// override), so a depset equals only itself — and every empty depset of
/// an order is the order's shared empty set (Order.emptyDepset). Paired
/// capture O/reports: `depset([1]) == depset([1])` is False. Natively the
/// identity is the shared DAG node.
#[derive(Clone, Debug, Allocative)]
pub(crate) struct DepsetItem(pub Depset);

impl DepsetItem {
    pub(crate) fn key(&self) -> (&'static str, usize) {
        let node = &self.0.node;
        if node.empty {
            (node.order.name(), 0)
        } else {
            (node.order.name(), Arc::as_ptr(node) as usize)
        }
    }
}

impl PartialEq for DepsetItem {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for DepsetItem {}

impl PartialOrd for DepsetItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DepsetItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

fn identity_hash(value: Value<'_>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.identity().hash(&mut hasher);
    hasher.finish()
}

/// A configured target, compared by identity (AbstractConfiguredTarget has
/// no equals override): the one `Arc<Target>` per ConfiguredTargetKey for
/// the whole analysis (N55, crate::engine `ActionPlanning`), so a snapshot
/// taken by one target and a snapshot taken by another — and each
/// consumer's own `ctx.attr` value — are all the same instance.
#[derive(Clone, Debug, Allocative)]
pub(crate) struct TargetItem(#[allocative(skip)] pub Arc<Target>);

impl TargetItem {
    fn key(&self) -> (String, Vec<(&str, u64)>) {
        (
            self.0.label.canonical_form(),
            self.0
                .providers
                .iter()
                .map(|(key, value)| (key.as_str(), identity_hash(value.value())))
                .collect(),
        )
    }
}

impl PartialEq for TargetItem {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for TargetItem {}

impl PartialOrd for TargetItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TargetItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self == other {
            return std::cmp::Ordering::Equal;
        }
        self.key().cmp(&other.key())
    }
}

/// A runfiles object, compared by identity (crate::runfiles::Runfiles::identity_key).
#[derive(Clone, Debug, Allocative)]
pub(crate) struct RunfilesItem(#[allocative(skip)] pub Arc<crate::runfiles::Runfiles>);

impl PartialEq for RunfilesItem {
    fn eq(&self, other: &Self) -> bool {
        self.0.identity_key() == other.0.identity_key()
    }
}

impl Eq for RunfilesItem {}

impl PartialOrd for RunfilesItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RunfilesItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.identity_key().cmp(&other.0.identity_key())
    }
}

/// A CcCompilationContext.HeaderInfo (immutable, CcCompilationContext.java
/// :797-800), compared by identity like its equals/hashCode over the
/// identity token (:784-795; crate::cc_common::HeaderInfo's `id`).
#[derive(Clone, Debug, Allocative)]
pub(crate) struct HeaderInfoItem(pub Arc<crate::cc_common::HeaderInfo>);

impl PartialEq for HeaderInfoItem {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl Eq for HeaderInfoItem {}

impl PartialOrd for HeaderInfoItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeaderInfoItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.id.cmp(&other.0.id)
    }
}

/// A Starlark function (StarlarkFunction.isImmutable is always true,
/// net/starlark/java/eval/StarlarkFunction.java:272-276): a global `def` of
/// a loaded `.bzl` file, or any other `def`/`lambda` — a closure, a nested
/// def, a lambda — retained by the heap that evaluates the depset call
/// ([`FunctionRef::Retained`]). Equality is identity
/// (StarlarkFunction.equals/hashCode compare the per-instantiation identity
/// token, :255-270): two items are equal exactly when they are the same
/// function object.
#[derive(Clone, Debug, Allocative)]
pub(crate) struct FunctionItem(#[allocative(skip)] FunctionRef);

#[derive(Clone, Debug)]
enum FunctionRef {
    /// A frozen function with a frozen heap that keeps it alive
    /// (starlark::values::Heap::owned_frozen_value: the frozen heaps the
    /// evaluating heap referenced).
    Owned(OwnedFrozenValue),
    /// A function the evaluating heap retains until its module freezes
    /// (starlark::values::RetainedValue): the module of an analysis, a
    /// `.bzl` file or a BUILD file, which is frozen once its evaluation
    /// succeeded, so the depset (owned Rust data, outside every heap) can
    /// hold the function past that heap. Before the freeze only that heap
    /// can reach the depset; after it the handle owns the frozen function
    /// (the frozen module heap, which also keeps every heap the evaluation
    /// referenced alive — the function of a dependency's frozen provider
    /// included).
    Retained(Arc<RetainedFunction>),
}

/// Unreachable: a depset holding a value retained by a heap
/// ([`FunctionRef::Retained`], [`StructItem::retained`]) is reachable from
/// that heap only until the heap's module froze — the depset was created by
/// an evaluation of that heap, and nothing carries a depset out of an
/// evaluation but the frozen module's values — and after the freeze the
/// handle owns the frozen value.
const RETAINED_REACH: &str = "a retained depset element value is reached before its module froze, on another heap, or after a freeze that dropped it (no value the module keeps reached it)";

#[derive(Debug)]
struct RetainedFunction {
    handle: starlark::values::RetainedValue,
    /// The function's repr (`<function NAME from MODULE>`), which its
    /// freeze keeps.
    repr: Box<str>,
}

/// An item's identity: the frozen function's address, known for a global
/// def and for a function that was frozen when retained (a dependency's or
/// a loaded module's), and for every retained function once its module
/// froze; before that, the retention handle (one per function and heap).
/// An unfrozen function is never the same object as a frozen one, and a
/// handle resolves to the address of the same function after the freeze,
/// so equality is the same relation before and after (only the order of
/// unequal items may change; it orders transient sets only).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FunctionIdentity {
    Frozen(usize),
    Pending(usize),
}

impl FunctionItem {
    /// A frozen function with an owner that keeps it alive.
    pub(crate) fn owned(function: OwnedFrozenValue) -> Self {
        FunctionItem(FunctionRef::Owned(function))
    }

    /// `function` retained by `heap` (None unless the heap retains,
    /// starlark::values::Heap::enable_retention).
    pub(crate) fn retained<'v>(heap: Heap<'v>, function: Value<'v>) -> Option<Self> {
        let repr = function.to_repr().into_boxed_str();
        let handle = heap.retain(function)?;
        Some(FunctionItem(FunctionRef::Retained(Arc::new(
            RetainedFunction { handle, repr },
        ))))
    }

    fn identity(&self) -> FunctionIdentity {
        match &self.0 {
            FunctionRef::Owned(function) => {
                FunctionIdentity::Frozen(function.value().identity_address())
            }
            FunctionRef::Retained(function) => match function.handle.frozen_address() {
                Some(address) => FunctionIdentity::Frozen(address),
                None => FunctionIdentity::Pending(function.handle.handle_address()),
            },
        }
    }

    /// The function on `heap`.
    pub(crate) fn alloc<'v>(&self, heap: Heap<'v>) -> Value<'v> {
        match &self.0 {
            FunctionRef::Owned(function) => heap.access_owned_frozen_value(function),
            FunctionRef::Retained(function) => {
                heap.retained_value(&function.handle).expect(RETAINED_REACH)
            }
        }
    }

    /// Whether the function is retained and not frozen yet.
    fn pending(&self) -> bool {
        matches!(&self.0, FunctionRef::Retained(function) if function.handle.is_pending())
    }

    fn pending_handle(&self) -> Option<&starlark::values::RetainedValue> {
        match &self.0 {
            FunctionRef::Retained(function) if function.handle.is_pending() => {
                Some(&function.handle)
            }
            _ => None,
        }
    }

    /// The function's repr.
    pub(crate) fn repr(&self) -> String {
        match &self.0 {
            FunctionRef::Owned(function) => function.value().to_repr(),
            FunctionRef::Retained(function) => function.repr.to_string(),
        }
    }
}

impl PartialEq for FunctionItem {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

impl Eq for FunctionItem {}

impl PartialOrd for FunctionItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FunctionItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let (left, right) = (self.identity(), other.identity());
        if left == right {
            return std::cmp::Ordering::Equal;
        }
        (self.repr(), left).cmp(&(other.repr(), right))
    }
}

/// The depset item of a Starlark function `value` (a `def` or lambda) in
/// `eval`: a frozen function — a global def of a loaded `.bzl` file, a
/// dependency's provider's closure, a loaded module's lambda — owned by the
/// frozen heaps the evaluating heap references; a function of this
/// evaluation, not frozen yet, retained by the evaluating heap when that
/// heap retains ([`FunctionItem::retained`]).
pub(crate) fn function_item<'v>(
    eval: &Evaluator<'v, '_, '_>,
    value: Value<'v>,
) -> Option<FunctionItem> {
    match value.unpack_frozen() {
        Some(frozen) => Some(FunctionItem::owned(eval.heap().owned_frozen_value(frozen))),
        None => FunctionItem::retained(eval.heap(), value),
    }
}

/// The retained values not frozen yet that a new depset node of `direct`
/// elements and `children` holds: those of its elements (functions and
/// struct elements retained by the evaluating heap, nested depsets' own) and
/// its children's. A depset value of the node anchors them, so the module
/// freeze freezes exactly the retained values a value it keeps can reach
/// through depsets (starlark::values::Heap::anchor); the others — a
/// discarded depset's closures, which may capture values that cannot be
/// frozen such as `ctx` — are dropped with the heap.
pub(crate) fn pending_handles(
    direct: &[Item],
    children: &[Arc<crate::starlark_types::DepsetNode>],
) -> Option<Arc<Vec<starlark::values::RetainedValue>>> {
    fn collect(item: &Item, out: &mut Vec<starlark::values::RetainedValue>) {
        match item {
            Item::Function(function) => out.extend(function.pending_handle().cloned()),
            Item::Struct(structure) => {
                if let Some(handle) = structure.retained.as_ref().filter(|h| h.is_pending()) {
                    out.push(handle.clone());
                    for (_, field) in &structure.fields {
                        collect(field, out);
                    }
                }
            }
            Item::Tuple(items) => items.iter().for_each(|item| collect(item, out)),
            Item::Depset(depset) => extend(depset.0.node.pending.as_deref(), out),
            _ => {}
        }
    }
    fn extend(
        pending: Option<&Vec<starlark::values::RetainedValue>>,
        out: &mut Vec<starlark::values::RetainedValue>,
    ) {
        if let Some(pending) = pending {
            out.extend(pending.iter().filter(|h| h.is_pending()).cloned());
        }
    }
    let mut out = Vec::new();
    for item in direct {
        collect(item, &mut out);
    }
    for child in children {
        extend(child.pending.as_deref(), &mut out);
    }
    if out.is_empty() {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|handle| seen.insert(handle.handle_address()));
    Some(Arc::new(out))
}

impl Item {
    /// Whether the item holds a function retained by the evaluating heap
    /// and not frozen yet (outside of a retained struct element, which
    /// already stands for its contents).
    pub(crate) fn has_pending_function(&self) -> bool {
        match self {
            Item::Function(function) => function.pending(),
            Item::Tuple(items) | Item::List(items) => items.iter().any(Item::has_pending_function),
            Item::Dict(dict) => dict
                .0
                .iter()
                .any(|(key, value)| key.has_pending_function() || value.has_pending_function()),
            Item::Struct(item) => item.retained.is_some(),
            _ => false,
        }
    }
}

/// Starlark.isImmutable of a value, as far as the native profile can tell.
enum Mutability {
    Immutable,
    Mutable,
    /// A value class whose isImmutable the native profile does not model.
    Unknown(String),
}

/// A `def` or lambda (`<function NAME from MODULE>`) rather than another
/// value of type `function` (a built-in's `<built-in function NAME>`).
/// The type is checked first: the repr of any other value (a struct or
/// provider instance holding large depsets) is never computed.
fn is_starlark_def(value: Value<'_>) -> bool {
    value.get_type() == "function" && {
        let repr = value.to_repr();
        repr.starts_with("<function ") && repr.contains(" from ")
    }
}

/// Starlark.isImmutable (net/starlark/java/eval/Starlark.java:156-167) and
/// the classes' isImmutable overrides: String/Boolean/StarlarkInt/NoneType,
/// Label, Artifact, SymlinkEntry, Depset, configured targets, Runfiles,
/// StarlarkFunction and CcCompilationContext.HeaderInfo are immutable; a Tuple when its elements are
/// (Tuple.java); StarlarkList/Dict/StarlarkSet when frozen; a StarlarkInfo
/// (struct or provider instance) when its provider is exported and every
/// field value is immutable (StarlarkInfoNoSchema.java:196-208,
/// StarlarkInfoWithSchema.java:141-155); a BuiltinFunction never
/// (StarlarkValue.isImmutable default).
fn mutability(value: Value<'_>, depth: usize) -> Mutability {
    use Mutability::*;
    if depth > MAX_DEPTH {
        return Unknown("value nested deeper than 128".to_owned());
    }
    let all = |values: &mut dyn Iterator<Item = Value<'_>>| -> Mutability {
        let mut result = Immutable;
        for value in values {
            match mutability(value, depth + 1) {
                Mutable => return Mutable,
                Unknown(kind) => result = Unknown(kind),
                Immutable => {}
            }
        }
        result
    };
    if value.is_none()
        || value.unpack_bool().is_some()
        || value.unpack_str().is_some()
        || value.get_type() == "int"
        || File::from_value(value).is_some()
        || SymlinkEntry::from_value(value).is_some()
        || crate::starlark_types::unpack_label(value).is_some()
        || Depset::from_value(value).is_some()
        || crate::starlark_types::TargetValue::from_value(value).is_some()
        || crate::runfiles::Runfiles::from_value(value).is_some()
        || crate::cc_common::HeaderInfo::from_value(value).is_some()
        || is_starlark_def(value)
    {
        return Immutable;
    }
    if let Some(tuple) = TupleRef::from_value(value) {
        return all(&mut tuple.iter());
    }
    if matches!(value.get_type(), "list" | "dict" | "set") {
        if value.unpack_frozen().is_some() {
            return Immutable;
        }
        // An immutable copy not frozen yet (`cc_internal.freeze`) is
        // immutable in Bazel whatever it holds (Dict.isImmutable and
        // StarlarkList.isImmutable test the container's own mutability):
        // its native snapshot copies a mutable value it holds, and the
        // struct or provider element holding it is retained whole
        // ([`snapshot`]), so a later mutation stays visible like in Bazel.
        let elements: Vec<Value<'_>> = if let Some(list) = ListRef::from_value(value)
            && ListRef::is_immutable_unfrozen(value)
        {
            list.iter().collect()
        } else if DictRef::is_immutable_unfrozen(value)
            && let Some(dict) = DictRef::from_value(value)
        {
            dict.iter().flat_map(|(key, item)| [key, item]).collect()
        } else {
            return Mutable;
        };
        return match all(&mut elements.into_iter()) {
            Mutable => Immutable,
            other => other,
        };
    }
    if let Some(structure) = StructRef::from_value(value) {
        return all(&mut structure.iter().map(|(_, value)| value));
    }
    if let Some((_, _, fields, _)) = crate::providers::instance_parts(value) {
        // Native instances exist only for exported providers.
        return all(&mut fields.into_iter().map(|(_, value)| value));
    }
    if matches!(value.get_type(), "builtin_function_or_method") || {
        let repr = value.to_repr();
        value.get_type() == "function" && repr.starts_with("<built-in ")
    } {
        return Mutable;
    }
    Unknown(value.get_type().to_owned())
}

/// Depset.checkElement (collect/nestedset/Depset.java:125-152) in the strict
/// mode (`--incompatible_always_check_depset_elements`, default true): a
/// mutable value, then a top-level list or dict.
pub(crate) fn check_element(value: Value<'_>) -> anyhow::Result<()> {
    match mutability(value, 0) {
        Mutability::Mutable => bail!("depset elements must not be mutable values"),
        Mutability::Unknown(kind) => bail!(
            "a depset element containing a value of type '{kind}' is not implemented in the native profile (its immutability is not modelled)"
        ),
        Mutability::Immutable => {}
    }
    if ListRef::from_value(value).is_some() || value.get_type() == "dict" {
        bail!(
            "depsets cannot contain items of type '{}'",
            value.get_type()
        );
    }
    Ok(())
}

/// A list or dict copy (`cc_internal.freeze`, immutable but not frozen
/// yet) holding a function of this evaluation that is not frozen yet is
/// only supported inside a struct or provider element, which is retained
/// whole ([`struct_item`]): `to_list()` re-allocates any other list or dict
/// on a temporary module heap ([`alloc_frozen_container`]), where the
/// pending function cannot be reached, and [`pending_handles`] does not
/// anchor functions below lists and dicts. Such a container directly in the
/// element or in its tuples fails explicitly (genuine Bazel accepts it).
pub(crate) fn check_pending_containers(item: &Item) -> anyhow::Result<()> {
    fn unretained(item: &Item) -> bool {
        match item {
            Item::List(_) | Item::Dict(_) => item.has_pending_function(),
            Item::Tuple(items) => items.iter().any(unretained),
            _ => false,
        }
    }
    if unretained(item) {
        bail!(
            "a depset element containing a list or dict holding a function of this evaluation that is not frozen yet (outside a struct or provider element) is not implemented in the native profile"
        );
    }
    Ok(())
}

/// `item`, the snapshot of the struct or provider instance `value`: holding
/// a function of this evaluation that is not frozen yet, it keeps `value`
/// itself, retained by the evaluating heap ([`StructItem::retained`]).
fn struct_item<'v>(
    eval: &Evaluator<'v, '_, '_>,
    value: Value<'v>,
    mut item: StructItem,
    holds_mutable: bool,
) -> anyhow::Result<Item> {
    if holds_mutable && value.unpack_frozen().is_none() {
        // A mutable value below an immutable copy: the element itself when
        // the evaluating heap retains (else the copy).
        item.retained = eval.heap().retain(value);
        if item.retained.is_some() {
            return Ok(Item::Struct(Arc::new(item)));
        }
    }
    if item
        .fields
        .iter()
        .any(|(_, field)| field.has_pending_function())
    {
        item.retained = Some(eval.heap().retain(value).ok_or_else(|| {
            anyhow::anyhow!(
                "a depset element containing a function of an evaluation whose module is not frozen is not implemented in the native profile"
            )
        })?);
    }
    Ok(Item::Struct(Arc::new(item)))
}

/// The snapshot of the struct or provider instance `value` ([`snapshot`]),
/// built by `build`; for a frozen value, shared (mem3).
///
/// A frozen value never changes, so every snapshot of it is the same
/// element: the first one is kept in [`frozen_snapshots`] by the value's
/// address and handed to every later snapshot of the value — a dependency's
/// provider put into the depsets of many dependents (rules_cc's toolchain
/// `FeatureInfo`/`ArgsListInfo` trees) is one owned snapshot instead of one
/// per depset — and the element's value ([`StructItem::frozen`]) is `value`
/// itself, as in Bazel (the element object, Depset.checkElement), instead of
/// a copy on a private frozen heap. The element holds `value` with the
/// evaluating heap's frozen heaps (Heap::owned_frozen_value, which keeps
/// the heap of every frozen value this evaluation can reach alive), so while
/// the snapshot lives, its address names `value` and no other value.
fn shared_frozen_struct<'v>(
    eval: &Evaluator<'v, '_, '_>,
    value: Value<'v>,
    depth: usize,
    build: impl FnOnce() -> anyhow::Result<Item>,
) -> anyhow::Result<Item> {
    let Some(frozen) = value.unpack_frozen() else {
        return build();
    };
    let address = value.identity_address();
    if let Some(shared) = frozen_snapshots::get(address) {
        // The bound a snapshot taken here would hit (its deepest value at
        // `depth + height`), whether or not the value was snapshotted at a
        // shallower place before.
        if depth + usize::from(shared.height) > MAX_DEPTH {
            bail!("depset element exceeds nesting depth limit {MAX_DEPTH}");
        }
        return Ok(Item::Struct(shared));
    }
    let item = build()?;
    if let Item::Struct(element) = &item
        && element.retained.is_none()
        && element
            .frozen
            .set(eval.heap().owned_frozen_value(frozen))
            .is_ok()
    {
        frozen_snapshots::insert(address, element);
    }
    Ok(item)
}

/// The live snapshots of frozen struct and provider values by the value's
/// address ([`shared_frozen_struct`]). An entry is weak: a snapshot no
/// depset holds any more is dropped with its hold on the value, and then
/// the address may name another value later — a dead entry is a miss and is
/// replaced. Dead entries are purged when a shard has doubled since its last
/// purge.
mod frozen_snapshots {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex, Weak};

    use super::StructItem;

    const SHARDS: usize = 64;

    #[derive(Default)]
    struct Shard {
        entries: HashMap<usize, Weak<StructItem>>,
        purge_at: usize,
    }

    static SHARDED: LazyLock<Vec<Mutex<Shard>>> =
        LazyLock::new(|| (0..SHARDS).map(|_| Mutex::default()).collect());

    fn shard(address: usize) -> std::sync::MutexGuard<'static, Shard> {
        // Heap values are word aligned; mix the bits above the alignment.
        let index = (address >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58;
        SHARDED[index % SHARDS]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn get(address: usize) -> Option<Arc<StructItem>> {
        shard(address).entries.get(&address)?.upgrade()
    }

    pub(super) fn insert(address: usize, element: &Arc<StructItem>) {
        let mut shard = shard(address);
        if shard.entries.len() >= shard.purge_at {
            shard.entries.retain(|_, entry| entry.strong_count() > 0);
            shard.purge_at = (shard.entries.len() * 2).max(1024);
        }
        shard.entries.insert(address, Arc::downgrade(element));
    }
}

/// The owned snapshot of a checked (immutable) element.
pub(crate) fn snapshot<'v>(
    value: Value<'v>,
    eval: &Evaluator<'v, '_, '_>,
    depth: usize,
) -> anyhow::Result<Item> {
    let mut mutable = false;
    snapshot_in(value, eval, depth, false, &mut mutable)
}

/// [`snapshot`] below an immutable copy not frozen yet (`within_copy`),
/// whose mutable lists and dicts are copied; `mutable` is set when one was,
/// and the innermost struct or provider instance around it is retained
/// whole ([`StructItem::retained`]) so that the element is the object
/// itself, like Bazel's (a copy would not see a later mutation).
fn snapshot_in<'v>(
    value: Value<'v>,
    eval: &Evaluator<'v, '_, '_>,
    depth: usize,
    within_copy: bool,
    mutable: &mut bool,
) -> anyhow::Result<Item> {
    let snapshot = |value: Value<'v>, eval: &Evaluator<'v, '_, '_>, depth: usize| {
        let mut seen = false;
        let item = snapshot_in(value, eval, depth, within_copy, &mut seen);
        (item, seen)
    };
    let mut nested = |value: Value<'v>, eval: &Evaluator<'v, '_, '_>, depth: usize| {
        let (item, seen) = snapshot(value, eval, depth);
        *mutable |= seen;
        item
    };
    if depth > MAX_DEPTH {
        bail!("depset element exceeds nesting depth limit {MAX_DEPTH}");
    }
    let gap = |what: &str| -> anyhow::Result<Item> {
        bail!("a depset element containing {what} is not implemented in the native profile")
    };
    Ok(if let Some(file) = File::from_value(value) {
        Item::File(file.clone())
    } else if let Some(entry) = SymlinkEntry::from_value(value) {
        Item::Symlink(Box::new(entry.clone()))
    } else if let Some(text) = value.unpack_str() {
        Item::String(text.to_owned())
    } else if let Some(label) = crate::starlark_types::label_item(value) {
        label
    } else if let Some(flag) = value.unpack_bool() {
        Item::Bool(flag)
    } else if let Some(number) = value.unpack_i32() {
        Item::Int(number)
    } else if value.get_type() == "int" {
        bail!("depset integers outside the signed 32-bit range are unsupported");
    } else if value.is_none() {
        Item::None
    } else if let Some(tuple) = TupleRef::from_value(value) {
        Item::Tuple(
            tuple
                .iter()
                .map(|item| nested(item, eval, depth + 1))
                .collect::<anyhow::Result<_>>()?,
        )
    } else if let Some(depset) = Depset::from_value(value) {
        Item::Depset(DepsetItem(depset.clone()))
    } else if let Some(target) = crate::starlark_types::TargetValue::from_value(value) {
        Item::Target(TargetItem(target.0.clone()))
    } else if let Some(runfiles) = crate::runfiles::Runfiles::from_value(value) {
        Item::Runfiles(RunfilesItem(Arc::new(runfiles.clone())))
    } else if let Some(info) = crate::cc_common::HeaderInfo::from_value(value) {
        Item::HeaderInfo(HeaderInfoItem(Arc::new(info.clone())))
    } else if is_starlark_def(value) {
        match function_item(eval, value) {
            Some(function) => Item::Function(function),
            None => {
                return gap(
                    "a function that is not frozen yet, outside a rule, aspect, .bzl or BUILD evaluation",
                );
            }
        }
    } else if let Some(structure) = StructRef::from_value(value) {
        shared_frozen_struct(eval, value, depth, || {
            let mut held = false;
            let mut fields = structure
                .iter()
                .map(|(name, value)| {
                    let (item, seen) = snapshot(value, eval, depth + 1);
                    held |= seen;
                    Ok((IStr::new(name.as_str()), item?))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            struct_item(eval, value, StructItem::new(None, fields, None), held)
        })?
    } else if crate::providers::is_instance(value) {
        shared_frozen_struct(eval, value, depth, || {
            let (identity, name, fields, location) =
                crate::providers::instance_parts(value).expect("a provider instance has its parts");
            let mut held = false;
            let item = StructItem::new(
                Some((IStr::new(&identity), IStr::new(&name))),
                fields
                    .into_iter()
                    .map(|(name, value)| {
                        let (item, seen) = snapshot(value, eval, depth + 1);
                        held |= seen;
                        Ok((IStr::new(&name), item?))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
                location,
            );
            struct_item(eval, value, item, held)
        })?
    } else if let Some(list) = ListRef::from_value(value) {
        // Only a frozen list or an immutable copy (whose elements passed
        // the element check) passes the element check; a mutable list
        // below an immutable copy is copied.
        let copy = ListRef::is_immutable_unfrozen(value);
        if value.unpack_frozen().is_none() && !copy {
            if !within_copy {
                bail!("depset elements must not be mutable values");
            }
            *mutable = true;
        }
        let mut seen = false;
        let items = list
            .iter()
            .map(|item| snapshot_in(item, eval, depth + 1, within_copy || copy, &mut seen))
            .collect::<anyhow::Result<_>>()?;
        *mutable |= seen;
        Item::List(items)
    } else if let Some(dict) = DictRef::from_value(value) {
        let copy = DictRef::is_immutable_unfrozen(value);
        if value.unpack_frozen().is_none() && !copy {
            if !within_copy {
                bail!("depset elements must not be mutable values");
            }
            *mutable = true;
        }
        let mut seen = false;
        let items = dict
            .iter()
            .map(|(key, value)| {
                Ok((
                    snapshot_in(key, eval, depth + 1, within_copy || copy, &mut seen)?,
                    snapshot_in(value, eval, depth + 1, within_copy || copy, &mut seen)?,
                ))
            })
            .collect::<anyhow::Result<_>>()?;
        *mutable |= seen;
        Item::Dict(DictItem(items))
    } else if value.get_type() == "set" {
        return gap("a frozen set (immutable in Bazel; no owned native snapshot)");
    } else {
        return gap(&format!("a value of type '{}'", value.get_type()));
    })
}

/// Evaluates `code` with the analysis globals and Starlark's `struct`
/// (crate::starlark_types tests).
#[cfg(test)]
pub(crate) fn tests_eval(code: &str) -> Result<String, String> {
    tests::eval(code)
}

#[cfg(test)]
mod tests {
    use starlark::environment::{Globals, Module};
    use starlark::eval::Evaluator;
    use starlark::syntax::{AstModule, Dialect};

    pub(super) fn eval(code: &str) -> Result<String, String> {
        let globals = crate::starlark_types::analysis_test_globals();
        let ast = AstModule::parse("t.bzl", code.to_owned(), &Dialect::Standard)
            .map_err(|e| e.to_string())?;
        Module::with_temp_heap(|module| {
            let mut evaluator = Evaluator::new(&module);
            evaluator
                .eval_module(ast, &globals)
                .map(|value| value.to_str())
                .map_err(|e| e.to_string())
        })
    }

    #[test]
    fn structs_are_snapshotted_with_struct_semantics() {
        assert_eq!(
            eval(
                "s = struct(b = (1, None), a = 'x')\nd = depset([s, struct(a = 'x', b = (1, None)), struct(a = 'y', b = ())])\nl = d.to_list()\n\"%s %s %s %s %s\" % (len(l), l[0] == s, l[0], type(l[1]), repr(d))"
            ),
            Ok("2 True struct(a = \"x\", b = (1, None)) struct depset([struct(a = \"x\", b = (1, None)), struct(a = \"y\", b = ())])".to_owned())
        );
        // A mutable field value, a top-level list, a built-in function.
        for (code, message) in [
            (
                "depset([struct(x = [1])])",
                "depset elements must not be mutable values",
            ),
            (
                "depset([[1]])",
                "depset elements must not be mutable values",
            ),
            (
                "depset([(1, [2])])",
                "depset elements must not be mutable values",
            ),
            (
                "depset([struct(f = len)])",
                "depset elements must not be mutable values",
            ),
            (
                "depset([struct(a = 1), 'x'])",
                "cannot add an item of type 'string' to a depset of 'struct'",
            ),
            (
                "depset(['x'], transitive = [depset([struct()])])",
                "cannot add an item of type 'struct' to a depset of 'string'",
            ),
        ] {
            let error = eval(code).unwrap_err();
            assert!(error.contains(message), "{code}: {error}");
        }
        // Depsets compare by identity (paired capture O/reports).
        assert_eq!(
            eval(
                "\"%s %s %s\" % (len(depset([struct(d = depset([1])), struct(d = depset([1]))]).to_list()), depset([1]) == depset([1]), depset() == depset())"
            ),
            Ok("2 False True".to_owned())
        );
        // Nested depsets and None are values too.
        assert_eq!(
            eval(
                "i = depset([1])\nd = depset([struct(d = i, n = None), struct(d = i, n = None)])\nl = d.to_list()\n\"%s %s %s\" % (len(l), l[0].d == i, l[0].n)"
            ),
            Ok("1 True None".to_owned())
        );
    }

    /// Evaluates `code` with the globals of a frozen module (its lists and
    /// dicts are frozen, like a loaded `.bzl` file's or a dependency's).
    fn eval_with_frozen(frozen_code: &str, code: &str) -> Result<String, String> {
        let globals = crate::starlark_types::analysis_test_globals();
        let frozen = Module::with_temp_heap(|module| {
            let ast = AstModule::parse("f.bzl", frozen_code.to_owned(), &Dialect::Standard)
                .map_err(|e| e.to_string())?;
            Evaluator::new(&module)
                .eval_module(ast, &globals)
                .map_err(|e| e.to_string())?;
            module.freeze().map_err(|e| format!("{e:?}"))
        })?;
        let ast = AstModule::parse("t.bzl", code.to_owned(), &Dialect::Standard)
            .map_err(|e| e.to_string())?;
        Module::with_temp_heap(|module| {
            for name in frozen.names() {
                let value = frozen.get(name.as_str()).unwrap();
                module.set(
                    name.as_str(),
                    module.heap().access_owned_frozen_value(&value),
                );
            }
            let mut evaluator = Evaluator::new(&module);
            evaluator
                .eval_module(ast, &globals)
                .map(|value| value.to_str())
                .map_err(|e| e.to_string())
        })
    }

    /// MEM3: a struct element is allocated once, frozen, and shared by every
    /// allocation (each `to_list()`), its list/dict fields on the same heap.
    #[test]
    fn struct_elements_are_one_shared_frozen_value() {
        let item = super::StructItem::new(
            None,
            vec![
                ("l".into(), super::Item::List(vec![super::Item::Int(1)])),
                ("s".into(), super::Item::String("x".to_owned())),
            ],
            None,
        );
        Module::with_temp_heap(|module| {
            let first = item.alloc(module.heap());
            let second = item.alloc(module.heap());
            assert!(first.ptr_eq(second));
            assert!(first.unpack_frozen().is_some());
            assert_eq!(first.to_repr(), "struct(l = [1], s = \"x\")");
        });
        let frozen = item.frozen.get().expect("allocated once");
        assert_eq!(frozen.owner().refs().count(), 0);
    }

    /// mem3: a frozen struct or provider value's snapshot is shared by every
    /// snapshot of it (and of the frozen values inside it), and its element
    /// is the value itself, not a copy on a heap of its own.
    #[test]
    fn frozen_elements_are_shared_snapshots_of_the_value() {
        let globals = crate::starlark_types::analysis_test_globals();
        let frozen = Module::with_temp_heap(|module| {
            let ast = AstModule::parse(
                "f.bzl",
                "I = struct(n = 1, l = [1])\nS = struct(b = I, a = 'x', l = [2], t = (I,))"
                    .to_owned(),
                &Dialect::Standard,
            )
            .unwrap();
            Evaluator::new(&module).eval_module(ast, &globals).unwrap();
            module.freeze().unwrap()
        });
        let value = frozen.get("S").unwrap();
        let inner = frozen.get("I").unwrap();
        Module::with_temp_heap(|module| {
            let eval = Evaluator::new(&module);
            let local = module.heap().access_owned_frozen_value(&value);
            let local_inner = module.heap().access_owned_frozen_value(&inner);
            let (Ok(super::Item::Struct(first)), Ok(super::Item::Struct(second))) = (
                super::snapshot(local, &eval, 0),
                super::snapshot(local, &eval, 0),
            ) else {
                panic!("struct snapshots");
            };
            assert!(std::sync::Arc::ptr_eq(&first, &second));
            // The struct inside, snapshotted on its own, is the same element
            // as the field's.
            let Ok(super::Item::Struct(alone)) = super::snapshot(local_inner, &eval, 0) else {
                panic!("struct snapshot");
            };
            let field = first
                .fields
                .iter()
                .find(|(name, _)| name == "b")
                .map(|(_, item)| item);
            assert!(
                matches!(field, Some(super::Item::Struct(shared)) if std::sync::Arc::ptr_eq(shared, &alone))
            );
            // Its element is the value itself, the same repr and fields.
            let element = first.alloc(module.heap());
            assert!(element.ptr_eq(local));
            assert_eq!(
                element.to_repr(),
                "struct(a = \"x\", b = struct(l = [1], n = 1), l = [2], t = (struct(l = [1], n = 1),))"
            );
        });
        // A struct of this evaluation is snapshotted anew, as before.
        assert_eq!(
            eval_with_frozen(
                "I = struct(n = 1)",
                "s = struct(i = I)\nl = depset([s]).to_list() + depset([s, I]).to_list()\n\"%s %s %s\" % (len(l), l[0] == l[1], l[2] == I)"
            ),
            Ok("3 True True".to_owned())
        );
    }

    /// mem3 review F1: `dir()` of an element is Bazel's sorted list
    /// (Starlark.dir, a TreeSet) whether the element is the frozen struct
    /// itself (fields given in reverse order), a copy of a struct of this
    /// evaluation, or a struct built from a snapshot alone (no value; what a
    /// decoded snapshot would be): `Value::dir_attr` sorts.
    #[test]
    fn element_dir_is_sorted_whatever_the_element_value() {
        assert_eq!(
            eval_with_frozen(
                "S = struct(z = 1, b = 2, a = 3)",
                "s = struct(y = 1, c = 2)\n\"%s %s %s %s\" % (dir(S), dir(depset([S]).to_list()[0]), dir(depset([s]).to_list()[0]), repr(depset([S]).to_list()[0]))"
            ),
            Ok("[\"a\", \"b\", \"z\"] [\"a\", \"b\", \"z\"] [\"c\", \"y\"] struct(a = 3, b = 2, z = 1)".to_owned())
        );
        let item = super::StructItem::new(
            None,
            vec![
                ("a".into(), super::Item::Int(3)),
                ("z".into(), super::Item::Int(1)),
            ],
            None,
        );
        Module::with_temp_heap(|module| {
            let globals = crate::starlark_types::analysis_test_globals();
            module.set("e", item.alloc(module.heap()));
            let ast = AstModule::parse("t.bzl", "dir(e)".to_owned(), &Dialect::Standard).unwrap();
            let value = Evaluator::new(&module).eval_module(ast, &globals).unwrap();
            assert_eq!(value.to_repr(), "[\"a\", \"z\"]");
        });
    }

    /// mem3 review F2: a shared snapshot of a frozen struct is checked
    /// against the nesting bound where it is reused, as a snapshot taken
    /// there would be: the same error first or after a shallower use.
    #[test]
    fn shared_snapshots_keep_the_nesting_bound() {
        // S: a struct of height 127 (a frozen list nested 126 deep), which
        // `check_element` does not descend into (frozen lists are immutable).
        let frozen = "def n(k):\n    v = []\n    for _ in range(k):\n        v = [v]\n    return v\nS = struct(l = n(126))";
        let deep = "depset([struct(a = struct(b = S))])";
        for code in [
            deep.to_owned(),
            format!("d = depset([S])\nd.to_list()\n{deep}"),
        ] {
            let error = eval_with_frozen(frozen, &code).unwrap_err();
            assert!(
                error.contains("exceeds nesting depth limit 128"),
                "{code}: {error}"
            );
        }
        // Within the bound both ways.
        assert_eq!(
            eval_with_frozen(
                frozen,
                "len(depset([struct(a = S)]).to_list() + depset([S]).to_list())"
            ),
            Ok("2".to_owned())
        );
    }

    #[test]
    fn frozen_lists_and_dicts_inside_elements() {
        const FROZEN: &str = "L = [1, ('t',)]\nL2 = [1, ('t',)]\nD = {'b': 2, 'a': [1]}\nD2 = {'a': [1], 'b': 2}\nN = [[1], {'k': [2]}]";
        // Equality element-wise / by contents; a list never equals a tuple;
        // dict insertion order kept, not compared.
        assert_eq!(
            eval_with_frozen(
                FROZEN,
                "l = depset([struct(l = L), struct(l = L2), struct(l = tuple(L)), struct(m = D), struct(m = D2)]).to_list()\n\"%s %r %s %s %s\" % (len(l), l, type(l[0].l), l[0].l == L, l[2].m == D2)"
            ),
            Ok("3 [struct(l = [1, (\"t\",)]), struct(l = (1, (\"t\",))), struct(m = {\"b\": 2, \"a\": [1]})] list True True".to_owned())
        );
        // The re-allocated containers are frozen, also nested ones.
        for (code, message) in [
            (
                "depset([struct(l = L)]).to_list()[0].l.append(1)",
                "trying to mutate a frozen list value",
            ),
            (
                "depset([struct(n = N)]).to_list()[0].n[0].append(1)",
                "trying to mutate a frozen list value",
            ),
            (
                "depset([struct(n = N)]).to_list()[0].n[1].pop('k')",
                "trying to mutate a frozen dict value",
            ),
            (
                "depset([struct(m = D)]).to_list()[0].m['a'].append(2)",
                "trying to mutate a frozen list value",
            ),
            // Top-level frozen lists and dicts stay rejected.
            ("depset([L])", "depsets cannot contain items of type 'list'"),
            ("depset([D])", "depsets cannot contain items of type 'dict'"),
            // A mutable list is still a mutable element.
            (
                "depset([struct(l = [1])])",
                "depset elements must not be mutable values",
            ),
            // Lambdas stay explicit.
            (
                "depset([struct(f = lambda: 1)])",
                "is not implemented in the native profile",
            ),
        ] {
            let error = eval_with_frozen(FROZEN, code).unwrap_err();
            assert!(error.contains(message), "{code}: {error}");
        }
        // A tuple holding a frozen list may be a top-level element.
        assert_eq!(
            eval_with_frozen(FROZEN, "repr(depset([(L,), (L2,), (N,)]))"),
            Ok("depset([([1, (\"t\",)],), ([[1], {\"k\": [2]}],)])".to_owned())
        );
    }

    /// `is_starlark_def` checks the type before it computes a repr, with the
    /// truth table of the repr-first predicate it replaced: only a value of
    /// type `function` printing as `<function NAME from MODULE>` (a `def` or
    /// a lambda) is a Starlark function; structs, tuples, provider instances
    /// and providers, built-ins and bound methods are not.
    #[test]
    fn starlark_defs_are_recognized_by_type_then_repr() {
        use starlark::environment::{GlobalsBuilder, LibraryExtension};
        use starlark::values::Value;
        use starlark::values::list::ListRef;
        use starlark::values::tuple::TupleRef;
        fn repr_first(value: Value<'_>) -> bool {
            let repr = value.to_repr();
            value.get_type() == "function"
                && repr.starts_with("<function ")
                && repr.contains(" from ")
        }
        let globals = GlobalsBuilder::extended_by(&[LibraryExtension::StructType])
            .with(crate::starlark_types::analysis_globals)
            .with(crate::providers::globals)
            .build();
        // provider() needs a .bzl loading context.
        let context = crate::loading::ExtensionContext {
            byte_strings: false,
            label: crate::label::Label::parse("//pkg:defs.bzl", "").unwrap(),
            repositories: std::sync::Arc::new(crate::repository::RepositorySet::new(
                std::path::PathBuf::from("."),
            )),
        };
        let code = r#"
P = provider(fields = ["x"])

def f():
    pass

[
    ("struct", struct(a = 1, d = depset([1]), f = f), False),
    ("tuple", (1, f), False),
    ("provider instance", P(x = depset(["a"])), False),
    ("provider", P, False),
    ("DefaultInfo", DefaultInfo, False),
    ("def", f, True),
    ("lambda", lambda: 1, True),
    ("builtin", len, False),
    ("bound method", "x".upper, False),
    ("depset", depset([1]), False),
    ("string", "<function f from x>", False),
    ("None", None, False),
    ("list", [f], False),
    ("dict", {"f": f}, False),
]
"#;
        Module::with_temp_heap(|module| {
            let ast =
                AstModule::parse("//pkg:defs.bzl", code.to_owned(), &Dialect::Standard).unwrap();
            let mut evaluator = Evaluator::new(&module);
            evaluator.extra = Some(&context);
            let cases = evaluator.eval_module(ast, &globals).unwrap();
            let cases = ListRef::from_value(cases).unwrap();
            assert_eq!(cases.len(), 14);
            for case in cases.iter() {
                let [name, value, expected] = TupleRef::from_value(case).unwrap().content() else {
                    panic!("a (name, value, expected) case");
                };
                let (name, expected) =
                    (name.unpack_str().unwrap(), expected.unpack_bool().unwrap());
                assert_eq!(super::is_starlark_def(*value), expected, "{name}");
                assert_eq!(repr_first(*value), expected, "{name}");
            }
        });
    }

    /// Functions of an evaluation whose module is not frozen yet: retained
    /// by its heap across a garbage collection of the module evaluation,
    /// the element struct itself given back, and owned by the frozen module
    /// afterwards, the same objects (identity equality) on another heap.
    #[test]
    fn retained_functions_survive_gc_and_freeze() {
        let globals = crate::starlark_types::analysis_test_globals();
        let code = r#"
f = lambda: "x"
S = struct(f = f, t = (f,))
D = depset([S, struct(f = f, t = (f,))])
T = depset([(f, 1), (f, 1), (lambda: "y", 1)])
N1 = len([[str(i)] for i in range(50000)])
N2 = len([(i, str(i)) for i in range(50000)])
L = D.to_list()
R = "%s %s %s %s %s" % (len(L), L[0] == S, L[0].f(), L[0].t[0] == f, len(T.to_list()))
"#;
        let frozen = Module::with_temp_heap(|module| {
            module.heap().enable_retention();
            let ast = AstModule::parse("m.bzl", code.to_owned(), &Dialect::Standard).unwrap();
            let mut evaluator = Evaluator::new(&module);
            evaluator.eval_module(ast, &globals).unwrap();
            drop(evaluator);
            // The evaluation collected garbage with the depsets alive.
            assert!(module.heap().peak_allocated_bytes() > module.heap().allocated_bytes());
            module.freeze().unwrap()
        });
        assert_eq!(
            frozen.get("R").unwrap().unpack_str(),
            Some("1 True x True 2")
        );
        let after = r#"
l = D.to_list()
"%s %s %s %s %s %r" % (len(l), l[0] == S, l[0].f(), len(depset([S, struct(f = S.f, t = S.t)], transitive = [D]).to_list()), [x[0]() for x in T.to_list()], D)
"#;
        let ast = AstModule::parse("t.bzl", after.to_owned(), &Dialect::Standard).unwrap();
        let result = Module::with_temp_heap(|module| {
            for name in ["D", "S", "T"] {
                let value = frozen.get(name).unwrap();
                module.set(name, module.heap().access_owned_frozen_value(&value));
            }
            Evaluator::new(&module)
                .eval_module(ast, &globals)
                .map(|value| value.to_str())
                .map_err(|e| e.to_string())
        });
        assert_eq!(
            result,
            Ok("1 True x 1 [\"x\", \"y\"] depset([struct(f = <function lambda from m.bzl>, t = (<function lambda from m.bzl>,))])".to_owned())
        );
        // Without retention (an evaluation that is not frozen), the gap.
        let error = eval("depset([struct(f = lambda: 1)])").unwrap_err();
        assert!(
            error.contains("outside a rule, aspect, .bzl or BUILD evaluation is not implemented in the native profile"),
            "{error}"
        );
    }

    #[test]
    fn existing_element_kinds_keep_their_order_and_dedup() {
        assert_eq!(
            eval("str(depset(['b', 'a', 'b'], transitive = [depset(['c', 'a'])]).to_list())"),
            Ok("[\"c\", \"a\", \"b\"]".to_owned())
        );
        let _ = Globals::standard();
    }
}
