//! Immutable Starlark values of plain data, shared by content (mem3).
//!
//! Bazel hands out immutable lists and dicts in several places a fresh copy
//! at a time: `ctx.fragments.cpp.copts` and the other configuration fragment
//! lists (StarlarkList.immutableCopyOf), a rule's `string_dict` and
//! `string_list_dict` attribute values (Dict.immutableCopyOf), the expanded
//! options of `cc_common` helpers. Natively each copy was a value on a frozen
//! heap of its own, which the calling heap — and so a target's frozen
//! analysis heap — kept for the rest of the build: tens of thousands of small
//! heaps (OpenROAD: 37,710 for the fragment lists alone; rules_py: 58,874
//! for `string_dict` attributes), each with its fixed costs.
//!
//! A frozen value of strings is the same observable value as any other with
//! the same contents: equal, the same type and repr, and mutating it fails
//! the same way (`trying to mutate a frozen list value`); Starlark has no
//! identity comparison. So one value per distinct content is shared by every
//! caller: its heap lives for the rest of the process (a build has few
//! distinct contents; a target's own copy lived as long before).
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::{LazyLock, Mutex};

use starlark::values::dict::AllocDict;
use starlark::values::list::AllocList;
use starlark::values::{FrozenHeap, FrozenHeapRef, FrozenValue, Heap, Value};

use crate::fast_hash::FxBuildHasher;

const SHARDS: usize = 16;

type Table = HashMap<String, (FrozenHeapRef, FrozenValue), FxBuildHasher>;

static SHARED: LazyLock<Vec<Mutex<Table>>> =
    LazyLock::new(|| (0..SHARDS).map(|_| Mutex::default()).collect());

/// The shared value of `key` (an unambiguous encoding of the content) on
/// `heap`, built on a heap of its own the first time.
fn shared<'v>(
    heap: Heap<'v>,
    key: String,
    build: impl FnOnce(&FrozenHeap) -> FrozenValue,
) -> Value<'v> {
    let hash = FxBuildHasher::default().hash_one(key.as_str());
    let mut table = SHARED[crate::fast_hash::shard_of(hash, SHARDS)]
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (owner, value) = table.entry(key).or_insert_with(|| {
        let frozen = FrozenHeap::new();
        let value = build(&frozen);
        (frozen.into_ref(), value)
    });
    heap.add_reference(owner);
    value.to_value()
}

/// Appends `text` to `key` length-prefixed, so that no two contents encode
/// alike.
fn push(key: &mut String, text: &str) {
    use std::fmt::Write as _;
    let _ = write!(key, "{}:", text.len());
    key.push_str(text);
}

/// A frozen list of `items`.
pub(crate) fn string_list<'v, S: AsRef<str>>(heap: Heap<'v>, items: &[S]) -> Value<'v> {
    if items.is_empty() {
        return crate::subrule_fragments::empty_list();
    }
    let mut key = String::from("l");
    for item in items {
        push(&mut key, item.as_ref());
    }
    shared(heap, key, |frozen| {
        frozen.alloc(AllocList(items.iter().map(AsRef::as_ref)))
    })
}

/// A frozen dict of `entries` (string keys and values), in their order.
pub(crate) fn string_dict<'v, K: AsRef<str>, V: AsRef<str>>(
    heap: Heap<'v>,
    entries: &[(K, V)],
) -> Value<'v> {
    let mut key = String::from("d");
    for (name, value) in entries {
        push(&mut key, name.as_ref());
        push(&mut key, value.as_ref());
    }
    shared(heap, key, |frozen| {
        frozen.alloc(AllocDict(
            entries
                .iter()
                .map(|(name, value)| (name.as_ref(), value.as_ref())),
        ))
    })
}

/// A frozen dict of `entries` (string keys, frozen lists of strings), in
/// their order.
pub(crate) fn string_list_dict<'v>(heap: Heap<'v>, entries: &[(String, Vec<String>)]) -> Value<'v> {
    let mut key = String::from("m");
    for (name, values) in entries {
        push(&mut key, name);
        let _ = std::fmt::Write::write_fmt(&mut key, format_args!("{}:", values.len()));
        for value in values {
            push(&mut key, value);
        }
    }
    shared(heap, key, |frozen| {
        frozen.alloc(AllocDict(entries.iter().map(|(name, values)| {
            (
                name.as_str(),
                frozen.alloc(AllocList(values.iter().map(String::as_str))),
            )
        })))
    })
}

#[cfg(test)]
mod tests {
    use starlark::environment::Module;

    #[test]
    fn equal_contents_share_one_frozen_value() {
        Module::with_temp_heap(|module| {
            let heap = module.heap();
            let first = super::string_list(heap, &["a", "b"]);
            let second = super::string_list(heap, &["a".to_owned(), "b".to_owned()]);
            assert!(first.ptr_eq(second));
            assert!(first.unpack_frozen().is_some());
            assert_eq!(first.to_repr(), "[\"a\", \"b\"]");
            // Length prefixes keep different contents apart.
            assert!(!first.ptr_eq(super::string_list(heap, &["ab"])));
            assert!(!first.ptr_eq(super::string_list(heap, &["a", "b", ""])));
            let dict = super::string_dict(heap, &[("k", "v"), ("a", "b")]);
            assert_eq!(dict.to_repr(), "{\"k\": \"v\", \"a\": \"b\"}");
            assert!(dict.ptr_eq(super::string_dict(heap, &[("k", "v"), ("a", "b")])));
            assert!(!dict.ptr_eq(super::string_dict(heap, &[("a", "b"), ("k", "v")])));
            let empty = super::string_dict::<&str, &str>(heap, &[]);
            assert_eq!(empty.to_repr(), "{}");
            let lists = super::string_list_dict(heap, &[("k".to_owned(), vec!["v".to_owned()])]);
            assert_eq!(lists.to_repr(), "{\"k\": [\"v\"]}");
            assert!(!lists.ptr_eq(super::string_list_dict(heap, &[("k".to_owned(), vec![])])));
        });
    }
}
