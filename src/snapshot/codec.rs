//! The binary encoding of a [`PlannedRequest`] (L2-W4, PLAN-L2 §1d): postcard
//! (serde, varint integers) in a small sectioned container, plus the serde
//! field helpers the planned types use, and the full-analysis path's
//! hand-over ([`hand_over`]) that round-trips a request through the codec
//! under `BAZEL_RS_SNAPSHOT_ROUNDTRIP=1`.
//!
//! Container (all integers little-endian):
//!
//! | offset | content |
//! |---|---|
//! | 0 | magic `BZRSPLN1` |
//! | 8 | format version (u32) |
//! | 12 | section count (u32) |
//! | 16 | section table: per section its kind (u32) and length (u64) |
//! | … | the sections in table order: one `META` (everything but the actions), one `GROUPS` (the shared input groups, each once), then the actions in `NODES` chunks of at most [`CHUNK`] actions |
//!
//! The section framing is decoded without copying (borrowed slices), so a
//! reader can inspect the META section without touching the actions, and
//! large plans decode their chunks on several threads. The planned types
//! themselves are owned (they move into the scheduler); paths and byte
//! strings are encoded as raw bytes (serde's `PathBuf` refuses non-UTF-8
//! paths, and lone bytes exist in this codebase, crate::bazel_bytes).
//! Snapshots never survive a binary change (the store keys them by the
//! binary's identity), so the derives sit directly on the in-memory types:
//! no mirror types, no migrations.
//!
//! PA-1's shared input groups (crate::scheduler::InputGroup: a tool's
//! runfiles tree expanded once per build, held by every action using the
//! tool) are encoded ONCE: the GROUPS section is the table of the distinct
//! groups in first-seen order (the nodes in order, each node's groups in
//! order; built sequentially by pointer before the chunks encode in
//! parallel), and every NODES element is `(action, indices into the table)`
//! (PlannedAction::groups is never serialized per node: serde's `rc`
//! support would write each group once per holder — ~36.8 M entries on
//! ~/code's pythonworker instead of 1,868). Decoding builds the table first,
//! one `Arc` per entry, and every holder shares it, in its own group order;
//! an index out of range, a group listed twice by one action and a group
//! no action holds are errors. A group's `valid` flag is never encoded: the
//! scheduler's validation trusts it (scheduler::validate_node), so a
//! decoded group recomputes it from what it lists
//! (InputGroup::listed_valid).
//!
//! Paths in the GROUPS and NODES sections are written once per section
//! (MEM5): a section is its path table (the distinct path byte strings,
//! first-seen order) followed by its content, where every path is its
//! index in the table. An action reads thousands of the same paths as its
//! siblings (a cross-compiling toolchain's files, a runfiles tree): listed
//! in full they made `--config=linux_arm64 //src/rust/...`'s plan 1.28 GB
//! (55 MB tabled), and decoded one allocation per listing. Decoded, every
//! listing shares the table's one `SharedPath`, as the planner's do. META
//! and any postcard use outside a section keep paths as byte strings.
//!
//! What the encoding leaves out, by design: an action's resolved client
//! environment values (re-resolved by crate::request finalize on every run,
//! and never written to disk), the workspace status (placeholders, expanded
//! by finalize), an Args `map_each` function itself (an in-memory Starlark
//! value: its checked portable description stands in for it,
//! crate::snapshot::mapper; a request that still needs one without a
//! description cannot be encoded, [`EncodeError::NotSerializable`]), and
//! everything PA-1 keeps in process
//! (per-process identities and memos, docs/PLANNED_REQUEST.md): the tool
//! runfiles trees (crate::analysis_runtime::ToolRunfilesTree), the
//! planner's tree memo (crate::engine's ActionPlanning::input_groups and its
//! ExpandedTree entries), the shared-action keys
//! (crate::shared_actions::ActionKey, RegisteredAction::key) and the
//! FilesToRunProvider identities (crate::runfiles::FilesToRun); none of
//! them has a serde derive.

use crate::request::PlannedRequest;
use crate::scheduler::{Dependency, InputGroup, PlannedAction};
use crate::shared_path::SharedPath;
use serde::de::{Deserializer, Visitor};
use serde::ser::{Error as _, Serializer};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The container magic.
pub const MAGIC: &[u8; 8] = b"BZRSPLN1";
/// The container format version (bumped with any layout change; the store
/// also keys snapshots by the binary's identity). 2: the GROUPS section
/// (PA-1's shared input groups, integration-21). 3: portable Args
/// `map_each` functions (crate::snapshot::mapper). 4: META carries the
/// build event plan (crate::bep::plan).
// 7: incompatible skipped roots and BEP compatibility decisions in META.
// 8: GROUPS and NODES sections carry a path table, paths as indices (MEM5).
// 9: actions carry their console owner and raw progress message
// (crate::action_console).
// 10: a node's `groups_at` and a group's `runfiles` flag (shared runs of
// inputs in the middle of an action's own, docs/PLANNED_REQUEST.md).
// 11: a node's `groups_at` places its shared runs only; its runfiles trees
// stay after all of its own inputs (a PyCompile's Python runtime run beside
// its precompiler's runfiles tree).
// 12: path mapping (crate::path_mapping): Args groups and deferred vectors
// carry their mapped values, actions their mapped command line.
// 13: an action's path mapping carries the native Java actions' additional
// artifacts, `.jdeps` rewrite and mapped compiler flags.
// 14 (P8): portable `map_each` captures hold sets, structs, provider
// instances and Labels, function-free containers shared per section
// (shared_value).
// 15 (B123/S1): a `--keep_going` plan carries its failures' root causes
// (KeepGoingPlan::root_causes).
pub const FORMAT: u32 = 15;
/// Actions per NODES section (fixed: the encoding must not depend on the
/// machine).
pub const CHUNK: usize = 1024;
/// Below this many encoded action bytes, chunks decode on the calling thread.
const PARALLEL_DECODE_BYTES: usize = 4 << 20;
/// At most this many threads encode or decode the chunks of one plan (a
/// `query //src/...`-sized request has hundreds of chunks; the hit path
/// decodes beside the validation and replay threads).
pub const MAX_THREADS: usize = 8;
/// At most this many threads encode (and compress) the chunks of one plan:
/// the analysis snapshot's save encodes on the main thread's critical path,
/// after the analysis (~/code's 470 MB plan: 16 threads ~0.5 s, 8 ~1 s).
pub const ENCODE_THREADS: usize = 16;

const SECTION_META: u32 = 1;
const SECTION_NODES: u32 = 2;
const SECTION_GROUPS: u32 = 3;

/// Why a request cannot be encoded.
#[derive(Debug)]
pub enum EncodeError {
    /// The request holds an in-memory value with no encoding (an Args
    /// `map_each` of a surviving action, crate::command_line::DeferredVector).
    NotSerializable(String),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSerializable(reason) => write!(f, "not serializable: {reason}"),
        }
    }
}

/// The sizes and times of one encoding (the record mode's report, PERF-PLAN).
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub nodes: usize,
    pub bytes: usize,
    pub meta_bytes: usize,
    /// The distinct shared input groups (the GROUPS table) and its bytes.
    pub groups: usize,
    pub group_bytes: usize,
    pub chunks: usize,
    pub encode: Duration,
    pub decode: Option<Duration>,
}

/// Everything but the actions, borrowed for encoding; field order is the
/// order of [`MetaOwned`].
#[derive(Serialize)]
struct Meta<'a> {
    command: &'a crate::request::RequestCommand,
    skipped: &'a [crate::label::Label],
    keep_going: &'a Option<crate::request::KeepGoingPlan>,
    execute: bool,
    requested: &'a [(crate::label::Label, crate::request::Produced)],
    aspect_reports: &'a [(String, crate::label::Label, Vec<crate::request::Produced>)],
    results: &'a [(crate::label::Label, Vec<crate::request::Produced>)],
    run_plans: &'a [(crate::label::Label, crate::request::PlannedRun)],
    configurations: &'a [crate::request::ConfigurationSummary],
    warnings: &'a [String],
    errors: &'a [String],
    build_info: &'a [String],
    bep: &'a crate::bep::plan::BepPlan,
}

#[derive(Deserialize)]
struct MetaOwned {
    command: crate::request::RequestCommand,
    skipped: Vec<crate::label::Label>,
    keep_going: Option<crate::request::KeepGoingPlan>,
    execute: bool,
    requested: Vec<(crate::label::Label, crate::request::Produced)>,
    aspect_reports: Vec<(String, crate::label::Label, Vec<crate::request::Produced>)>,
    results: Vec<(crate::label::Label, Vec<crate::request::Produced>)>,
    run_plans: Vec<(crate::label::Label, crate::request::PlannedRun)>,
    configurations: Vec<crate::request::ConfigurationSummary>,
    warnings: Vec<String>,
    errors: Vec<String>,
    build_info: Vec<String>,
    bep: crate::bep::plan::BepPlan,
}

fn postcard_error(error: postcard::Error, what: &str) -> EncodeError {
    EncodeError::NotSerializable(format!("{what}: {error}"))
}

/// Encode `request` (deterministic: the same request gives the same bytes).
pub fn encode(request: &PlannedRequest) -> Result<Vec<u8>, EncodeError> {
    encode_with_stats(request).map(|(bytes, _)| bytes)
}

/// The META section's content of `request`.
fn meta_of(request: &PlannedRequest) -> Meta<'_> {
    // Every field by name (no `..`): a new field of PlannedRequest is a
    // compile error here until the encoding carries it (META, or the NODES
    // chunks like `nodes`).
    let PlannedRequest {
        command,
        skipped,
        keep_going,
        execute,
        nodes: _,
        requested,
        aspect_reports,
        results,
        run_plans,
        configurations,
        warnings,
        errors,
        build_info,
        bep,
    } = request;
    Meta {
        command,
        skipped,
        keep_going,
        execute: *execute,
        requested,
        aspect_reports,
        results,
        run_plans,
        configurations,
        warnings,
        errors,
        build_info,
        bep,
    }
}

/// [`encode`], with its sizes and time.
pub fn encode_with_stats(request: &PlannedRequest) -> Result<(Vec<u8>, Stats), EncodeError> {
    let (parts, stats) = encode_parts(request)?;
    let mut bytes = Vec::with_capacity(stats.bytes);
    for part in &parts {
        bytes.extend_from_slice(part);
    }
    Ok((bytes, stats))
}

/// [`encode_with_stats`] as the parts whose concatenation is the encoding
/// (the section table, META, GROUPS, then each NODES chunk).
pub fn encode_parts(request: &PlannedRequest) -> Result<(Vec<Vec<u8>>, Stats), EncodeError> {
    encode_parts_with(request, |part| part)
}

/// [`encode_parts`], each part handed to `part` as soon as it is encoded
/// (a NODES chunk on the thread that encoded it), in the parts' order. The
/// analysis snapshot compresses them there
/// (crate::snapshot::format::compress_part): the plan, GBs for a large
/// build, is never held uncompressed while the planned request is still
/// in memory (MEM4).
pub fn encode_parts_with<T: Send>(
    request: &PlannedRequest,
    part: impl Fn(Vec<u8>) -> T + Sync,
) -> Result<(Vec<T>, Stats), EncodeError> {
    encode_parts_chunked(
        request,
        |groups| to_section(groups).map(|bytes| (bytes.len(), part(bytes))),
        |elements| to_section(elements).map(|bytes| (bytes.len(), part(bytes))),
        &part,
    )
}

/// [`encode_parts`] as compressed frames, each part's raw bytes cut into
/// frames of at most `frame` bytes and handed to `compress` as they are
/// written (crate::snapshot::format::compress_part's frames): a NODES chunk
/// streams into frames on the thread that encodes it, so no chunk's raw
/// bytes are ever held whole (~/code: 58 chunks of ~8 MB raw on 16 threads,
/// each with its doubling buffer and the copy its path table was prepended
/// to — the save's ~0.5 GB spike over the analysis). A chunk's path table
/// (written first in the raw bytes) and its body are framed apart: the
/// frames inflate to the same bytes, [`decode_stored`] reads a section
/// from any frames that end at its end.
pub fn encode_parts_framed(
    request: &PlannedRequest,
    frame: usize,
    compress: impl Fn(&[u8]) -> Vec<u8> + Sync,
) -> Result<(Vec<Frames>, Stats), EncodeError> {
    let compress: &(dyn Fn(&[u8]) -> Vec<u8> + Sync) = &compress;
    let frames_of = |bytes: Vec<u8>| {
        bytes
            .chunks(frame)
            .map(|piece| (piece.len(), compress(piece)))
            .collect::<Vec<_>>()
    };
    fn streamed<V: Serialize + ?Sized>(
        value: &V,
        frame: usize,
        compress: &(dyn Fn(&[u8]) -> Vec<u8> + Sync),
    ) -> Result<(usize, Frames), postcard::Error> {
        let (len, mut table, body) = to_section_streamed(value, FrameSink::new(frame, compress))?;
        table.extend(body);
        Ok((len, table))
    }
    encode_parts_chunked(
        request,
        |groups| streamed(groups, frame, compress),
        |elements| streamed(elements, frame, compress),
        &frames_of,
    )
}

/// [`encode_parts_with`] with each NODES chunk's elements encoded by
/// `chunk` into its length and part.
fn encode_parts_chunked<T: Send>(
    request: &PlannedRequest,
    groups: impl FnOnce(&Vec<GroupOut<'_>>) -> Result<(usize, T), postcard::Error> + Send,
    chunk: impl Fn(&Vec<(&PlannedAction, &[u32])>) -> Result<(usize, T), postcard::Error> + Sync,
    part: &(impl Fn(Vec<u8>) -> T + Sync),
) -> Result<(Vec<T>, Stats), EncodeError> {
    let start = Instant::now();
    let meta = postcard::to_stdvec(&meta_of(request))
        .map_err(|error| postcard_error(error, "the request outline"))?;
    // The shared input groups, each once, and every node's indices into
    // the table: sequential, before the chunks; the table encodes on a
    // thread of its own beside them.
    let (table, indices) = group_table(&request.nodes);
    let table_out = table_of(&table);
    let arena = crate::alloc_arena::current();
    let (groups, chunks) = std::thread::scope(|scope| {
        let groups = scope.spawn(|| {
            if let Some(arena) = arena {
                crate::alloc_arena::bind(arena);
            }
            groups(&table_out)
        });
        let chunks = encode_chunks(&request.nodes, &indices, &chunk);
        (groups.join(), chunks)
    });
    let (groups_len, groups) = groups
        .unwrap_or_else(|_| Err(postcard::Error::SerdeSerCustom))
        .map_err(|error| postcard_error(error, "the shared input groups"))?;
    let chunks = chunks?;
    let sections = 2 + chunks.len();
    let mut bytes = Vec::with_capacity(16 + 12 * sections);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&FORMAT.to_le_bytes());
    bytes.extend_from_slice(&(sections as u32).to_le_bytes());
    bytes.extend_from_slice(&SECTION_META.to_le_bytes());
    bytes.extend_from_slice(&(meta.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&SECTION_GROUPS.to_le_bytes());
    bytes.extend_from_slice(&(groups_len as u64).to_le_bytes());
    for (len, _) in &chunks {
        bytes.extend_from_slice(&SECTION_NODES.to_le_bytes());
        bytes.extend_from_slice(&(*len as u64).to_le_bytes());
    }
    let stats = Stats {
        nodes: request.nodes.len(),
        bytes: bytes.len()
            + meta.len()
            + groups_len
            + chunks.iter().map(|(len, _)| len).sum::<usize>(),
        meta_bytes: meta.len(),
        groups: table.len(),
        group_bytes: groups_len,
        chunks: chunks.len(),
        encode: start.elapsed(),
        decode: None,
    };
    let mut parts = Vec::with_capacity(3 + chunks.len());
    parts.push(part(bytes));
    parts.push(part(meta));
    parts.push(groups);
    parts.extend(chunks.into_iter().map(|(_, chunk)| chunk));
    Ok((parts, stats))
}

/// The NODES chunks of `nodes`, each encoded by `chunk` ([`encode_parts_chunked`]).
#[allow(clippy::type_complexity)]
fn encode_chunks<T: Send>(
    nodes: &[PlannedAction],
    indices: &[Vec<u32>],
    chunk: &(impl Fn(&Vec<(&PlannedAction, &[u32])>) -> Result<(usize, T), postcard::Error> + Sync),
) -> Result<Vec<(usize, T)>, EncodeError> {
    let encode_chunk = |(nodes, indices): &(&[PlannedAction], &[Vec<u32>])| {
        chunk(&chunk_elements(nodes, indices))
            .map_err(|error| EncodeError::NotSerializable(not_serializable_reason(nodes, error)))
    };
    let parts: Vec<(&[PlannedAction], &[Vec<u32>])> =
        nodes.chunks(CHUNK).zip(indices.chunks(CHUNK)).collect();
    // Chunks encode independently (the same bytes on any thread): a large
    // plan encodes them on a few scoped threads (the analysis snapshot's
    // save, L2-W5, encodes on the main thread before execution).
    on_threads_up_to(ENCODE_THREADS, &parts, encode_chunk)
        .into_iter()
        .map(|chunk| {
            chunk.unwrap_or_else(|| {
                Err(EncodeError::NotSerializable(
                    "the planned actions: the encoder panicked".to_owned(),
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()
}

/// The GROUPS table of `nodes`: every distinct shared input group (by
/// value: equal groups of distinct allocations — the shared run of a walk
/// two threads resolved at once, a group rebuilt after a provisional fill —
/// are one entry, so the encoding never depends on which allocations a
/// parallel analysis happened to share) once, in first-seen order — the
/// nodes in order, each node's groups in order — and each node's indices
/// into it, in its group order.
fn group_table(nodes: &[PlannedAction]) -> (Vec<&InputGroup>, Vec<Vec<u32>>) {
    let mut positions: HashMap<*const InputGroup, u32> = HashMap::new();
    // Distinct groups by a hash of their encoding (equal hashes compared
    // by value, [`same_group`]): not their encodings themselves, every
    // path in full (OpenROAD: hundreds of MB beside the plan's encoding).
    let mut by_value: HashMap<(u64, usize), Vec<u32>> = HashMap::new();
    let mut table: Vec<&InputGroup> = Vec::new();
    let indices = nodes
        .iter()
        .map(|node| {
            node.groups
                .iter()
                .map(|group| {
                    *positions.entry(Arc::as_ptr(group)).or_insert_with(|| {
                        // A planned group is shared only when valid
                        // (scheduler::groups_apart), and the decoder's
                        // recomputed flag must agree.
                        debug_assert!(
                            group.valid && group.listed_valid(),
                            "internal error: shared input group {} is encoded but not valid",
                            group.root.display()
                        );
                        // A group that cannot be serialized fails the
                        // GROUPS section's encoding below.
                        let candidates =
                            group_hash(group).map(|key| by_value.entry(key).or_default());
                        if let Some(candidates) = &candidates
                            && let Some(&found) = candidates
                                .iter()
                                .find(|&&index| same_group(table[index as usize], group))
                        {
                            return found;
                        }
                        table.push(group);
                        let index = u32::try_from(table.len() - 1)
                            .expect("fewer than 2^32 shared input groups");
                        if let Some(candidates) = candidates {
                            candidates.push(index);
                        }
                        index
                    })
                })
                .collect()
        })
        .collect();
    (table, indices)
}

/// A hash of a group's encoding and its length, without the encoding
/// ([`group_table`]); `None` when it does not encode.
fn group_hash(group: &InputGroup) -> Option<(u64, usize)> {
    struct HashSink(crate::fast_hash::FxHasher, usize);
    impl postcard::ser_flavors::Flavor for HashSink {
        type Output = (u64, usize);
        fn try_extend(&mut self, data: &[u8]) -> postcard::Result<()> {
            use std::hash::Hasher as _;
            self.0.write(data);
            self.1 += data.len();
            Ok(())
        }
        fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
            self.try_extend(&[byte])
        }
        fn finalize(self) -> postcard::Result<(u64, usize)> {
            use std::hash::Hasher as _;
            Ok((self.0.finish(), self.1))
        }
    }
    postcard::serialize_with_flavor(
        &GroupOut::of(group),
        HashSink(crate::fast_hash::FxHasher::default(), 0),
    )
    .ok()
}

/// Whether two shared input groups encode alike: equal in every encoded
/// field (BAZEL_RS_SNAPSHOT=verify compares a snapshot's plan by value,
/// crate::snapshot::verify).
pub(crate) fn same_group(a: &InputGroup, b: &InputGroup) -> bool {
    std::ptr::eq(a, b)
        || postcard::to_stdvec(&GroupOut::of(a)).ok() == postcard::to_stdvec(&GroupOut::of(b)).ok()
}

/// The GROUPS section's content: each group field by field ([`GroupOut`]).
fn table_of<'a>(table: &[&'a InputGroup]) -> Vec<GroupOut<'a>> {
    table.iter().map(|group| GroupOut::of(group)).collect()
}

/// A NODES section's content: each action with its indices into the GROUPS
/// table (a bare PlannedAction never encodes its groups).
fn chunk_elements<'a>(
    nodes: &'a [PlannedAction],
    indices: &'a [Vec<u32>],
) -> Vec<(&'a PlannedAction, &'a [u32])> {
    nodes
        .iter()
        .zip(indices)
        .map(|(node, indices)| (node, indices.as_slice()))
        .collect()
}

/// One shared input group in the GROUPS table, borrowed for encoding:
/// every field of [`InputGroup`] but `valid`, which a decoded group
/// recomputes ([`GroupIn::into_group`]); field order is the order of
/// [`GroupIn`].
#[derive(Serialize)]
struct GroupOut<'a> {
    #[serde(with = "path")]
    root: &'a Path,
    runfiles: bool,
    #[serde(with = "path_pairs")]
    inputs: &'a [(SharedPath, SharedPath)],
    dependencies: &'a [Dependency],
    #[serde(with = "paths")]
    tree_inputs: &'a [PathBuf],
    #[serde(with = "paths")]
    symlink_inputs: &'a [PathBuf],
    #[serde(with = "paths")]
    constant_metadata: &'a [PathBuf],
    #[serde(with = "paths")]
    empty_files: &'a [PathBuf],
    #[serde(with = "shared_paths")]
    sources: &'a [SharedPath],
}

impl<'a> GroupOut<'a> {
    fn of(group: &'a InputGroup) -> Self {
        // Every field by name (no `..`): a new field of InputGroup is a
        // compile error here until the encoding carries it.
        let InputGroup {
            root,
            runfiles,
            inputs,
            dependencies,
            tree_inputs,
            symlink_inputs,
            constant_metadata,
            empty_files,
            sources,
            valid: _,
        } = group;
        GroupOut {
            root,
            runfiles: *runfiles,
            inputs,
            dependencies,
            tree_inputs,
            symlink_inputs,
            constant_metadata,
            empty_files,
            sources,
        }
    }
}

#[derive(Deserialize)]
struct GroupIn {
    #[serde(with = "path")]
    root: PathBuf,
    runfiles: bool,
    #[serde(with = "path_pairs")]
    inputs: Vec<(SharedPath, SharedPath)>,
    dependencies: Vec<Dependency>,
    #[serde(with = "paths")]
    tree_inputs: Vec<PathBuf>,
    #[serde(with = "paths")]
    symlink_inputs: Vec<PathBuf>,
    #[serde(with = "paths")]
    constant_metadata: Vec<PathBuf>,
    #[serde(with = "paths")]
    empty_files: Vec<PathBuf>,
    #[serde(with = "shared_paths")]
    sources: Vec<SharedPath>,
}

impl GroupIn {
    /// The decoded group, not valid yet: [`decode_groups`] recomputes its
    /// `valid` flag from what it lists, never taken from the bytes, since
    /// the scheduler's validation trusts it (a tampered destination must
    /// fail validation, not pass it).
    fn into_group(self) -> InputGroup {
        let GroupIn {
            root,
            runfiles,
            inputs,
            dependencies,
            tree_inputs,
            symlink_inputs,
            constant_metadata,
            empty_files,
            sources,
        } = self;
        InputGroup {
            root,
            runfiles,
            inputs,
            dependencies,
            tree_inputs,
            symlink_inputs,
            constant_metadata,
            empty_files,
            sources,
            valid: false,
        }
    }
}

/// The first action of `chunk` that cannot be encoded and why, for the
/// error text (postcard's own error does not carry serde's message).
fn not_serializable_reason(chunk: &[PlannedAction], error: postcard::Error) -> String {
    let Some(node) = chunk.iter().find(|node| postcard::to_stdvec(node).is_err()) else {
        return format!("the planned actions: {error}");
    };
    let blobs = embedded_blobs();
    let reason = if node
        .deferred
        .as_ref()
        .is_some_and(|deferred| deferred.uses_unportable_map_each())
    {
        "an Args map_each function expands a tree artifact at execution time".to_owned()
    } else if let Some((destination, _)) = node
        .action
        .embedded_inputs
        .iter()
        .find(|(_, bytes)| !blobs.contains(bytes))
    {
        format!(
            "embedded input {} is not a compiled-in blob",
            destination.display()
        )
    } else {
        error.to_string()
    };
    format!("action '{}': {reason}", node.action.id)
}

/// Whether `request` encodes to exactly `bytes`, checked one section at a
/// time (the round trip's check, without a second copy of the encoding).
fn encodes_to(request: &PlannedRequest, bytes: &[u8]) -> Result<bool, String> {
    fn encoded<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, String> {
        postcard::to_stdvec(value).map_err(|error| error.to_string())
    }
    fn tabled<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, String> {
        to_section(value).map_err(|error| error.to_string())
    }
    let sections = sections(bytes)?;
    if encoded(&meta_of(request))? != sections.meta {
        return Ok(false);
    }
    // The table rebuilt from the request (first-seen order), then every
    // chunk with its nodes' indices into it.
    let (table, indices) = group_table(&request.nodes);
    if tabled(&table_of(&table))? != sections.groups {
        return Ok(false);
    }
    let chunks: Vec<(&[PlannedAction], &[Vec<u32>])> = request
        .nodes
        .chunks(CHUNK)
        .zip(indices.chunks(CHUNK))
        .collect();
    if chunks.len() != sections.nodes.len() {
        return Ok(false);
    }
    for ((chunk, indices), section) in chunks.into_iter().zip(sections.nodes) {
        if tabled(&chunk_elements(chunk, indices))? != section {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The container's sections, borrowed: the META section, the GROUPS table
/// and the NODES chunks.
pub struct Sections<'a> {
    pub meta: &'a [u8],
    pub groups: &'a [u8],
    pub nodes: Vec<&'a [u8]>,
}

fn take<'a>(bytes: &mut &'a [u8], count: usize, what: &str) -> Result<&'a [u8], String> {
    if bytes.len() < count {
        return Err(format!("truncated planned request ({what})"));
    }
    let (head, rest) = bytes.split_at(count);
    *bytes = rest;
    Ok(head)
}

fn u32_at(bytes: &mut &[u8], what: &str) -> Result<u32, String> {
    let head = take(bytes, 4, what)?;
    Ok(u32::from_le_bytes(head.try_into().expect("four bytes")))
}

fn u64_at(bytes: &mut &[u8], what: &str) -> Result<u64, String> {
    let head = take(bytes, 8, what)?;
    Ok(u64::from_le_bytes(head.try_into().expect("eight bytes")))
}

/// Split an encoded request into its sections (no copying, no decoding).
pub fn sections(bytes: &[u8]) -> Result<Sections<'_>, String> {
    let mut rest = bytes;
    let table = section_table(&mut rest)?;
    let mut bodies = Vec::with_capacity(table.len());
    for (kind, length) in table {
        bodies.push((kind, take(&mut rest, length, "section")?));
    }
    if !rest.is_empty() {
        return Err("trailing bytes after the last section".to_owned());
    }
    let (meta, groups, nodes) = classify(bodies)?;
    Ok(Sections {
        meta,
        groups,
        nodes,
    })
}

/// The container's header: magic, format, and each section's kind and
/// length (`rest` is left at the first section).
fn section_table(rest: &mut &[u8]) -> Result<Vec<(u32, usize)>, String> {
    if take(rest, 8, "magic")? != MAGIC {
        return Err("not a planned request (bad magic)".to_owned());
    }
    let format = u32_at(rest, "format")?;
    if format != FORMAT {
        return Err(format!(
            "planned request format {format}, this binary reads {FORMAT}"
        ));
    }
    let count = u32_at(rest, "section count")? as usize;
    let mut table = Vec::with_capacity(count.min(1 << 16));
    for _ in 0..count {
        let kind = u32_at(rest, "section table")?;
        let length = usize::try_from(u64_at(rest, "section table")?)
            .map_err(|_| "section length overflows".to_owned())?;
        table.push((kind, length));
    }
    Ok(table)
}

/// The sections by kind: exactly one META, exactly one GROUPS, the NODES
/// chunks in order.
fn classify<T>(sections: Vec<(u32, T)>) -> Result<(T, T, Vec<T>), String> {
    let mut meta = None;
    let mut groups = None;
    let mut nodes = Vec::new();
    for (kind, body) in sections {
        match kind {
            SECTION_META if meta.is_none() => meta = Some(body),
            SECTION_GROUPS if groups.is_none() => groups = Some(body),
            SECTION_NODES => nodes.push(body),
            _ => return Err(format!("unexpected section kind {kind}")),
        }
    }
    Ok((
        meta.ok_or_else(|| "missing META section".to_owned())?,
        groups.ok_or_else(|| "missing GROUPS section".to_owned())?,
        nodes,
    ))
}

/// The GROUPS table: one `Arc` per entry, each flag recomputed.
fn decode_groups(section: &[u8]) -> Result<Vec<Arc<InputGroup>>, String> {
    let table: Vec<GroupIn> =
        from_section(section).map_err(|error| format!("shared input groups: {error}"))?;
    let mut groups: Vec<InputGroup> = table.into_iter().map(GroupIn::into_group).collect();
    // Each group's `valid` flag recomputed from what it lists (sorting its
    // paths: C++ compiles share hundreds of runs of thousands of headers),
    // the groups on several threads.
    let valid = on_threads(&groups, InputGroup::listed_valid);
    for (group, valid) in groups.iter_mut().zip(valid) {
        group.valid = valid.ok_or("shared input groups: a validity check panicked")?;
    }
    Ok(groups.into_iter().map(Arc::new).collect())
}

/// One NODES chunk, every action's groups resolved into `table` (the
/// decoded holders share its `Arc`s, in each action's own group order).
fn decode_chunk(chunk: &[u8], table: &[Arc<InputGroup>]) -> Result<Vec<PlannedAction>, String> {
    let elements: Vec<(PlannedAction, Vec<u32>)> =
        from_section(chunk).map_err(|error| format!("planned actions: {error}"))?;
    elements
        .into_iter()
        .map(|(mut node, indices)| {
            for (position, &index) in indices.iter().enumerate() {
                let group = table.get(index as usize).ok_or_else(|| {
                    format!(
                        "planned actions: action '{}' holds shared input group {index} of {}",
                        node.action.id,
                        table.len()
                    )
                })?;
                if indices[..position].contains(&index) {
                    return Err(format!(
                        "planned actions: action '{}' holds shared input group {index} twice",
                        node.action.id
                    ));
                }
                node.groups.push(Arc::clone(group));
            }
            // Shared runs in the middle of the own inputs: within them, and
            // only groups listable there; runfiles trees stay after all
            // (scheduler::PlannedAction::groups_at).
            if let Some(at) = node.groups_at
                && (at.inputs as usize > node.action.inputs.len()
                    || at.dependencies as usize > node.dependencies.len()
                    || !node
                        .groups
                        .iter()
                        .all(|group| group.runfiles || group.listable_between()))
            {
                return Err(format!(
                    "planned actions: action '{}' lists its shared input groups at {at:?}",
                    node.action.id
                ));
            }
            Ok(node)
        })
        .collect()
}

/// `work` over `items`, results in item order, on min(items, available
/// parallelism, [`MAX_THREADS`]) scoped threads that take the next item from
/// a shared counter (on the calling thread for one item or one thread).
/// `None` for an item whose work panicked.
fn on_threads<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<Option<R>> {
    on_threads_up_to(MAX_THREADS, items, work)
}

/// [`on_threads`] on at most `max` threads.
fn on_threads_up_to<T: Sync, R: Send>(
    max: usize,
    items: &[T],
    work: impl Fn(&T) -> R + Sync,
) -> Vec<Option<R>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(max)
        .min(items.len());
    let run = |item: &T| crate::internal_error::recoverable_asserted(|| work(item)).ok();
    if threads <= 1 {
        return items.iter().map(run).collect();
    }
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    // The encoders allocate in the caller's arena: their buffers come and
    // go, and its pages planning freed are reused rather than new arenas'
    // fresh pages added beside them (the analysis snapshot's save, at the
    // end of planning).
    let arena = crate::alloc_arena::current();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                if let Some(arena) = arena {
                    crate::alloc_arena::bind(arena);
                }
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        break;
                    };
                    let result = run(item);
                    *slots[index].lock().unwrap_or_else(PoisonError::into_inner) = result;
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap_or_else(PoisonError::into_inner))
        .collect()
}

/// Decode an encoded request.
pub fn decode(bytes: &[u8]) -> Result<PlannedRequest, String> {
    decode_cancellable(bytes, &AtomicBool::new(false))
}

/// What [`decode_cancellable`] reports once `cancel` was set.
pub const CANCELLED: &str = "planned actions: decoding cancelled";

/// [`decode`], giving up before each NODES chunk once `cancel` is set (a
/// snapshot hit attempt whose validation failed, crate::snapshot::hit).
pub fn decode_cancellable(bytes: &[u8], cancel: &AtomicBool) -> Result<PlannedRequest, String> {
    let sections = sections(bytes)?;
    let meta: MetaOwned = postcard::from_bytes(sections.meta)
        .map_err(|error| format!("planned request outline: {error}"))?;
    let groups = decode_groups(sections.groups)?;
    let total: usize = sections.nodes.iter().map(|chunk| chunk.len()).sum();
    let chunk = |chunk: &&[u8]| {
        if cancel.load(Ordering::Relaxed) {
            Err(CANCELLED.to_owned())
        } else {
            decode_chunk(chunk, &groups)
        }
    };
    let chunks: Vec<Result<Vec<PlannedAction>, String>> = if sections.nodes.len() > 1
        && total >= PARALLEL_DECODE_BYTES
    {
        on_threads(&sections.nodes, chunk)
            .into_iter()
            .map(|chunk| chunk.unwrap_or_else(|| Err("planned actions: decoder panicked".into())))
            .collect()
    } else {
        sections.nodes.iter().map(chunk).collect()
    };
    assemble(meta, groups, chunks)
}

/// [`decode_cancellable`] of a stored PLAN section (crate::snapshot::format::
/// compress_plan's frames), with its plan size: each section is inflated
/// only to be decoded, a NODES chunk on the thread that decodes it, and
/// dropped right after (MEM5) — the plan, hundreds of MB for a large
/// build, is never inflated whole beside its decoded actions. A section
/// that does not start and end on a frame boundary (a plan not written
/// part by part, crate::snapshot::format::assemble_compressed) decodes
/// from the whole inflated plan instead. An uncompressed section decodes
/// as it is.
pub fn decode_stored(
    stored: &[u8],
    cancel: &AtomicBool,
) -> Result<(PlannedRequest, usize), String> {
    use crate::snapshot::format::{inflate_frames, plan_frames};
    let Some(frames) = plan_frames(stored)? else {
        return decode_cancellable(stored, cancel).map(|request| (request, stored.len()));
    };
    let total: usize = frames.iter().map(|(raw, _)| raw).sum();
    let whole = || {
        let bytes = inflate_frames(&frames)?;
        decode_cancellable(&bytes, cancel).map(|request| (request, total))
    };
    // The header: the first frames, up to its section table.
    let mut header = Vec::new();
    let mut next = 0;
    let table = loop {
        let mut rest = header.as_slice();
        match section_table(&mut rest) {
            Ok(table) if rest.is_empty() => break table,
            Ok(_) => return whole(),
            Err(error) if error.starts_with("truncated") && next < frames.len() => {
                header.extend(inflate_frames(&frames[next..=next])?);
                next += 1;
            }
            Err(_) => return whole(),
        }
    };
    // Each section's frames: from the frame starting where it starts to
    // the one starting where it ends.
    let mut ranges = Vec::with_capacity(table.len());
    let mut offset = header.len();
    let mut frame = next;
    let mut frame_start = offset;
    for (kind, length) in table {
        if frame_start != offset {
            return whole();
        }
        let first = frame;
        let end = offset
            .checked_add(length)
            .ok_or("section length overflows")?;
        while frame_start < end && frame < frames.len() {
            frame_start += frames[frame].0;
            frame += 1;
        }
        if frame_start != end {
            return whole();
        }
        ranges.push((kind, &frames[first..frame]));
        offset = end;
    }
    if frame != frames.len() {
        return whole();
    }
    let (meta, groups, nodes) = classify(ranges)?;
    let meta: MetaOwned = postcard::from_bytes(&inflate_frames(meta)?)
        .map_err(|error| format!("planned request outline: {error}"))?;
    let groups = decode_groups(&inflate_frames(groups)?)?;
    let chunk = |frames: &&[(usize, &[u8])]| {
        if cancel.load(Ordering::Relaxed) {
            Err(CANCELLED.to_owned())
        } else {
            decode_chunk(&inflate_frames(frames)?, &groups)
        }
    };
    let node_bytes: usize = nodes
        .iter()
        .flat_map(|frames| frames.iter())
        .map(|(raw, _)| raw)
        .sum();
    let chunks: Vec<Result<Vec<PlannedAction>, String>> = if nodes.len() > 1
        && node_bytes >= PARALLEL_DECODE_BYTES
    {
        on_threads(&nodes, chunk)
            .into_iter()
            .map(|chunk| chunk.unwrap_or_else(|| Err("planned actions: decoder panicked".into())))
            .collect()
    } else {
        nodes.iter().map(chunk).collect()
    };
    assemble(meta, groups, chunks).map(|request| (request, total))
}

/// The decoded request of its decoded parts.
fn assemble(
    meta: MetaOwned,
    groups: Vec<Arc<InputGroup>>,
    chunks: Vec<Result<Vec<PlannedAction>, String>>,
) -> Result<PlannedRequest, String> {
    let mut nodes = Vec::with_capacity(chunks.iter().map(|c| c.as_ref().map_or(0, Vec::len)).sum());
    for chunk in chunks {
        nodes.extend(chunk?);
    }
    // Every entry is some action's (the encoder writes only held groups).
    if let Some(index) = groups
        .iter()
        .position(|group| Arc::strong_count(group) == 1)
    {
        return Err(format!(
            "shared input groups: group {index} of {} is held by no action",
            groups.len()
        ));
    }
    drop(groups);
    Ok(PlannedRequest {
        command: meta.command,
        skipped: meta.skipped,
        keep_going: meta.keep_going,
        execute: meta.execute,
        nodes,
        requested: meta.requested,
        aspect_reports: meta.aspect_reports,
        results: meta.results,
        run_plans: meta.run_plans,
        configurations: meta.configurations,
        warnings: meta.warnings,
        errors: meta.errors,
        build_info: meta.build_info,
        bep: meta.bep,
    })
}

// ---- the full-analysis hand-over -------------------------------------------

/// Round-trip every full-analysis request through the codec and execute the
/// DECODED one (`1`); the CI and A/B switch that proves the encoding loses
/// nothing execution and reporting read.
pub const ROUNDTRIP_VAR: &str = "BAZEL_RS_SNAPSHOT_ROUNDTRIP";
/// Write the encoded request to this file (the determinism gate compares
/// it across thread counts and loading-order jitter seeds).
pub const PLAN_OUT_VAR: &str = "BAZEL_RS_SNAPSHOT_PLAN_OUT";

/// The full-analysis path's hand-over of a planned request to execution
/// (crate::request): with [`ROUNDTRIP_VAR`]`=1` the request is encoded,
/// decoded and re-encoded (the bytes must be identical) and the decoded
/// request is returned; with [`PLAN_OUT_VAR`] the encoding is written to
/// that file; in the record mode (`BAZEL_RS_SNAPSHOT=record`) the encoding
/// is measured for its report. Without any of them nothing is encoded.
///
/// A request that cannot be encoded (a surviving `map_each`) is returned
/// as it is; the record mode reports why. A decoding or re-encoding
/// mismatch is an internal error of the codec.
pub fn hand_over(request: PlannedRequest) -> Result<PlannedRequest, String> {
    let roundtrip = std::env::var_os(ROUNDTRIP_VAR).is_some_and(|value| value == "1");
    let plan_out = std::env::var_os(PLAN_OUT_VAR).map(PathBuf::from);
    let record = crate::snapshot::record::active();
    if !roundtrip && plan_out.is_none() && !record {
        return Ok(request);
    }
    // What planning freed goes back to the system before the encoding's
    // peak (it would wait for its decay).
    crate::alloc_arena::purge();
    let (bytes, mut stats) = match encode_with_stats(&request) {
        Ok(encoded) => encoded,
        Err(error) => {
            crate::snapshot::record::note_plan(Err(error.to_string()));
            perf_line(&format!("not encoded ({error})"));
            return Ok(request);
        }
    };
    if let Some(path) = &plan_out
        && let Err(error) = std::fs::write(path, &bytes)
    {
        return Err(format!(
            "{PLAN_OUT_VAR}={}: {error}",
            path.to_string_lossy()
        ));
    }
    let result = if roundtrip {
        // The decoded request executes: the planned one is not needed any
        // more (one copy of the plan in memory, as on a hit) — but for its
        // `map_each` functions, which the decoded descriptions name (a hit
        // resolves them from their modules, crate::snapshot::mapper).
        let functions = crate::snapshot::mapper::functions(&request);
        drop(request);
        let start = Instant::now();
        let decoded = decode(&bytes).map_err(|error| {
            format!("internal error: the planned request does not decode: {error}")
        })?;
        crate::snapshot::mapper::fill_decoded(&decoded, functions)?;
        stats.decode = Some(start.elapsed());
        let same = encodes_to(&decoded, &bytes).map_err(|error| {
            format!("internal error: the decoded planned request does not encode: {error}")
        })?;
        if !same {
            return Err(format!(
                "internal error: the planned request does not round-trip ({} bytes encoded)",
                bytes.len()
            ));
        }
        decoded
    } else if record {
        let start = Instant::now();
        let decoded = decode(&bytes).map_err(|error| {
            format!("internal error: the planned request does not decode: {error}")
        })?;
        stats.decode = Some(start.elapsed());
        drop(decoded);
        request
    } else {
        request
    };
    drop(bytes);
    perf_line(&format!(
        "nodes={} bytes={} meta={} groups={} group_bytes={} chunks={} encode_ms={:.3} decode_ms={} roundtrip={}",
        stats.nodes,
        stats.bytes,
        stats.meta_bytes,
        stats.groups,
        stats.group_bytes,
        stats.chunks,
        stats.encode.as_secs_f64() * 1000.0,
        stats.decode.map_or_else(
            || "-".to_owned(),
            |d| format!("{:.3}", d.as_secs_f64() * 1000.0)
        ),
        u8::from(roundtrip),
    ));
    crate::snapshot::record::note_plan(Ok(stats));
    Ok(result)
}

/// `PERF-PLAN ...` on stderr under `BAZEL_RS_TIMING` (like PERF-REPO).
fn perf_line(text: &str) {
    if crate::diagnostic_switch(std::env::var_os("BAZEL_RS_TIMING")) {
        crate::snapshot::diag::line(&format!("PERF-PLAN {text}"));
    }
}

// ---- serde field helpers ---------------------------------------------------

/// A path as its raw bytes.
struct PathRef<'a>(&'a Path);

impl Serialize for PathRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let bytes = self.0.as_os_str().as_bytes();
        // In a GROUPS or NODES section ([`to_section`]): the path's index
        // in the section's table.
        match table_index(bytes) {
            Some(index) => serializer.serialize_u32(index),
            None => serializer.serialize_bytes(bytes),
        }
    }
}

/// A byte string as bytes (serde's `Vec<u8>` is a sequence of numbers).
struct BytesRef<'a>(&'a [u8]);

impl Serialize for BytesRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0)
    }
}

/// Owned bytes decoded from a byte string (a path's or a content's).
struct Bytes(Vec<u8>);

struct BytesVisitor;

impl Visitor<'_> for BytesVisitor {
    type Value = Vec<u8>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a byte string")
    }

    fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<Vec<u8>, E> {
        Ok(value.to_vec())
    }

    fn visit_byte_buf<E: serde::de::Error>(self, value: Vec<u8>) -> Result<Vec<u8>, E> {
        Ok(value)
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_byte_buf(BytesVisitor).map(Bytes)
    }
}

impl Bytes {
    fn path(self) -> PathBuf {
        PathBuf::from(OsString::from_vec(self.0))
    }
}

// ---- the per-section path table (MEM5) --------------------------------------

/// The paths of one GROUPS or NODES section, each once, in first-seen
/// order while the section encodes (thread-local: chunks encode on several
/// threads, each with its own table).
/// The section's runfiles entry lists likewise: each distinct list once
/// (by content), later listings as its index.
#[derive(Default)]
struct PathTable {
    /// The entries by their bytes' hash: indices into `entries` (each
    /// path's bytes once).
    positions: hashbrown::HashTable<u32>,
    entries: Vec<Box<[u8]>>,
    /// The lists written so far (kept alive: their addresses stay theirs).
    lists: Vec<crate::action::RunfilesEntries>,
    list_positions: crate::fast_hash::FxHashMap<usize, u32>,
    list_hashes: crate::fast_hash::FxHashMap<u64, Vec<u32>>,
    kept: Vec<crate::action::RunfilesEntries>,
    /// The shared `map_each` captured values written so far, likewise
    /// ([`shared_value`]).
    shared: Vec<crate::snapshot::mapper::SharedValue>,
    shared_positions: crate::fast_hash::FxHashMap<usize, u32>,
    shared_hashes: crate::fast_hash::FxHashMap<u64, Vec<u32>>,
    shared_kept: Vec<crate::snapshot::mapper::SharedValue>,
}

/// The decoded tables of one section.
struct DecodedTable {
    paths: Vec<SharedPath>,
    /// Runfiles names decoded from the path table, each once.
    names: Vec<Option<Arc<str>>>,
    lists: Vec<crate::action::RunfilesEntries>,
    shared: Vec<crate::snapshot::mapper::SharedValue>,
}

thread_local! {
    /// The table of the section this thread encodes, if any.
    static ENCODING: std::cell::RefCell<Option<PathTable>> = const { std::cell::RefCell::new(None) };
    /// The decoded table of the section this thread decodes, if any.
    static DECODING: std::cell::RefCell<Option<DecodedTable>> = const { std::cell::RefCell::new(None) };
}

/// The index of `bytes` in the path table of the section this thread
/// encodes (added if new), or `None` outside a section.
fn table_index(bytes: &[u8]) -> Option<u32> {
    ENCODING.with(|table| {
        let mut table = table.borrow_mut();
        let table = table.as_mut()?;
        let hash = path_table_hash(bytes);
        let PathTable {
            positions, entries, ..
        } = table;
        if let Some(&index) = positions.find(hash, |&index| *entries[index as usize] == *bytes) {
            return Some(index);
        }
        let index = u32::try_from(entries.len()).expect("fewer than 2^32 paths in one section");
        entries.push(bytes.into());
        positions.insert_unique(hash, index, |&index| {
            path_table_hash(&entries[index as usize])
        });
        Some(index)
    })
}

/// A path's hash in a [`PathTable`].
fn path_table_hash(bytes: &[u8]) -> u64 {
    use std::hash::BuildHasher;
    crate::fast_hash::FxBuildHasher::default().hash_one(bytes)
}

/// Whether this thread decodes a section.
fn decoding() -> bool {
    DECODING.with(|table| table.borrow().is_some())
}

/// The decoded table entry `index` as `make` maps it.
fn decoded<T, E: serde::de::Error>(
    index: u32,
    what: &str,
    make: impl FnOnce(&mut DecodedTable, usize) -> Option<T>,
) -> Result<T, E> {
    DECODING
        .with(|table| make(table.borrow_mut().as_mut()?, index as usize))
        .ok_or_else(|| E::custom(format!("{what} {index} is not in the section's table")))
}

/// Clears this thread's table when the section is done (or its encoder or
/// decoder panicked), so no later postcard call sees it.
struct TableScope;

impl Drop for TableScope {
    fn drop(&mut self) {
        ENCODING.with(|table| table.borrow_mut().take());
        DECODING.with(|table| table.borrow_mut().take());
    }
}

/// A GROUPS or NODES section: its path table (the distinct path byte
/// strings) followed by `value` with every path written as its index in
/// the table. The same value always gives the same bytes.
/// [`to_section`] written to `sink` as it is encoded: the section's length,
/// its path table's frames and its body's frames (the raw section is the
/// table followed by the body, as [`to_section`] writes it).
fn to_section_streamed<T: Serialize + ?Sized>(
    value: &T,
    sink: FrameSink<'_>,
) -> Result<(usize, Frames, Frames), postcard::Error> {
    let _scope = TableScope;
    ENCODING.with(|table| *table.borrow_mut() = Some(PathTable::default()));
    let (body_len, body, frame, compress) = postcard::serialize_with_flavor(value, sink)?;
    let table = ENCODING
        .with(|table| table.borrow_mut().take())
        .unwrap_or_default();
    let entries: Vec<BytesRef<'_>> = table.entries.iter().map(|entry| BytesRef(entry)).collect();
    let table = postcard::to_stdvec(&entries)?;
    let len = table.len() + body_len;
    let table = table
        .chunks(frame)
        .map(|piece| (piece.len(), compress(piece)))
        .collect();
    Ok((len, table, body))
}

/// `value`'s postcard bytes stored as
/// crate::snapshot::format::compress_plan stores them (the same bytes),
/// compressed frame by frame as they are written: a large section (the
/// DERIVE and INDEX sections, ~/code: ~150 MB raw each) is never held raw.
///
/// Payloads smaller than one frame compress inline with no threads; multi-frame
/// payloads lazily pipeline 4 MiB frames across up to 4 scoped workers with
/// recycled buffers so transient RAM stays bounded (~20-24 MiB) while emitting
/// byte-identical frames in order.
pub(crate) fn encode_compressed<T: Serialize + ?Sized>(
    value: &T,
) -> Result<Vec<u8>, postcard::Error> {
    use crate::snapshot::format;
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .clamp(1, 4);
    if workers <= 1 {
        let (_, frames, _, _) = postcard::serialize_with_flavor(
            value,
            FrameSink::new(format::FRAME, &format::deflate),
        )?;
        return Ok(format::assemble_compressed(vec![frames]));
    }
    let arena = crate::alloc_arena::current();
    std::thread::scope(|scope| {
        let frames = postcard::serialize_with_flavor(
            value,
            ParallelFrameSink::new(format::FRAME, workers, arena, scope),
        )?;
        Ok(format::assemble_compressed(vec![frames]))
    })
}

struct DeflatePool {
    work_tx: Option<std::sync::mpsc::SyncSender<(usize, Vec<u8>)>>,
    done_rx: std::sync::mpsc::Receiver<(usize, usize, Vec<u8>)>,
    recycle_rx: std::sync::mpsc::Receiver<Vec<u8>>,
}

struct ParallelFrameSink<'scope, 'env> {
    frame: usize,
    workers: usize,
    arena: Option<u32>,
    scope: &'scope std::thread::Scope<'scope, 'env>,
    buffer: Vec<u8>,
    next_index: usize,
    pool: Option<DeflatePool>,
}

impl<'scope, 'env> ParallelFrameSink<'scope, 'env> {
    fn new(
        frame: usize,
        workers: usize,
        arena: Option<u32>,
        scope: &'scope std::thread::Scope<'scope, 'env>,
    ) -> Self {
        assert!(frame > 0, "a frame holds bytes");
        Self {
            frame,
            workers,
            arena,
            scope,
            buffer: Vec::new(),
            next_index: 0,
            pool: None,
        }
    }

    fn ensure_pool(&mut self) -> &mut DeflatePool {
        if self.pool.is_none() {
            let (work_tx, work_rx) = std::sync::mpsc::sync_channel::<(usize, Vec<u8>)>(1);
            let work_rx = std::sync::Arc::new(std::sync::Mutex::new(work_rx));
            let (done_tx, done_rx) = std::sync::mpsc::channel::<(usize, usize, Vec<u8>)>();
            let (recycle_tx, recycle_rx) = std::sync::mpsc::channel::<Vec<u8>>();
            let arena = self.arena;
            for _ in 0..self.workers {
                let work_rx = std::sync::Arc::clone(&work_rx);
                let done_tx = done_tx.clone();
                let recycle_tx = recycle_tx.clone();
                self.scope.spawn(move || {
                    if let Some(arena) = arena {
                        crate::alloc_arena::bind(arena);
                    }
                    loop {
                        let job = work_rx
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .recv();
                        let Ok((index, mut raw)) = job else {
                            break;
                        };
                        let raw_len = raw.len();
                        let deflated = crate::snapshot::format::deflate(&raw);
                        raw.clear();
                        let _ = recycle_tx.send(raw);
                        if done_tx.send((index, raw_len, deflated)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(done_tx);
            drop(recycle_tx);
            self.pool = Some(DeflatePool {
                work_tx: Some(work_tx),
                done_rx,
                recycle_rx,
            });
        }
        self.pool.as_mut().expect("pool initialized")
    }

    fn flush_full(&mut self) {
        let frame = self.frame;
        let index = self.next_index;
        self.next_index += 1;
        self.ensure_pool();
        let pool = self.pool.as_ref().expect("pool initialized");
        let next_buf = pool
            .recycle_rx
            .try_recv()
            .unwrap_or_else(|_| Vec::with_capacity(frame));
        let full = std::mem::replace(&mut self.buffer, next_buf);
        if let Some(tx) = &pool.work_tx {
            let _ = tx.send((index, full));
        }
    }
}

impl postcard::ser_flavors::Flavor for ParallelFrameSink<'_, '_> {
    type Output = Vec<(usize, Vec<u8>)>;

    fn try_extend(&mut self, mut data: &[u8]) -> postcard::Result<()> {
        if self.buffer.capacity() == 0 {
            self.buffer.reserve_exact(self.frame.min(1 << 22));
        }
        while !data.is_empty() {
            let room = self.frame - self.buffer.len();
            let (now, rest) = data.split_at(room.min(data.len()));
            self.buffer.extend_from_slice(now);
            data = rest;
            if self.buffer.len() == self.frame {
                self.flush_full();
            }
        }
        Ok(())
    }

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.try_extend(&[byte])
    }

    fn finalize(mut self) -> postcard::Result<Self::Output> {
        let tail = if !self.buffer.is_empty() {
            let raw_len = self.buffer.len();
            let deflated = crate::snapshot::format::deflate(&self.buffer);
            self.buffer = Vec::new();
            Some((self.next_index, raw_len, deflated))
        } else {
            None
        };
        let Some(mut pool) = self.pool.take() else {
            return Ok(tail
                .into_iter()
                .map(|(_, raw_len, deflated)| (raw_len, deflated))
                .collect());
        };
        // Signal workers to finish after draining queued full frames.
        pool.work_tx = None;
        let mut results: Vec<(usize, usize, Vec<u8>)> = pool.done_rx.into_iter().collect();
        if let Some(tail) = tail {
            results.push(tail);
        }
        results.sort_unstable_by_key(|(index, _, _)| *index);
        Ok(results
            .into_iter()
            .map(|(_, raw_len, deflated)| (raw_len, deflated))
            .collect())
    }
}

/// Compressed frames: (raw bytes, compressed bytes) each.
pub type Frames = Vec<(usize, Vec<u8>)>;

/// A postcard output that compresses every `frame` bytes as they are
/// written ([`encode_parts_framed`]): its raw length and frames.
struct FrameSink<'a> {
    frame: usize,
    buffer: Vec<u8>,
    frames: Vec<(usize, Vec<u8>)>,
    len: usize,
    compress: &'a (dyn Fn(&[u8]) -> Vec<u8> + Sync),
}

impl<'a> FrameSink<'a> {
    fn new(frame: usize, compress: &'a (dyn Fn(&[u8]) -> Vec<u8> + Sync)) -> Self {
        assert!(frame > 0, "a frame holds bytes");
        FrameSink {
            frame,
            buffer: Vec::new(),
            frames: Vec::new(),
            len: 0,
            compress,
        }
    }

    fn flush(&mut self) {
        if !self.buffer.is_empty() {
            self.frames
                .push((self.buffer.len(), (self.compress)(&self.buffer)));
            self.len += self.buffer.len();
            self.buffer.clear();
        }
    }
}

impl<'a> postcard::ser_flavors::Flavor for FrameSink<'a> {
    type Output = (
        usize,
        Vec<(usize, Vec<u8>)>,
        usize,
        &'a (dyn Fn(&[u8]) -> Vec<u8> + Sync),
    );

    fn try_extend(&mut self, mut data: &[u8]) -> postcard::Result<()> {
        if self.buffer.capacity() == 0 {
            // One buffer for the whole section, at its full size at once.
            self.buffer.reserve_exact(self.frame.min(1 << 22));
        }
        while !data.is_empty() {
            let room = self.frame - self.buffer.len();
            let (now, rest) = data.split_at(room.min(data.len()));
            self.buffer.extend_from_slice(now);
            data = rest;
            if self.buffer.len() == self.frame {
                self.flush();
            }
        }
        Ok(())
    }

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.try_extend(&[byte])
    }

    fn finalize(mut self) -> postcard::Result<Self::Output> {
        self.flush();
        Ok((self.len, self.frames, self.frame, self.compress))
    }
}

fn to_section<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, postcard::Error> {
    let _scope = TableScope;
    ENCODING.with(|table| *table.borrow_mut() = Some(PathTable::default()));
    let body = postcard::to_stdvec(value)?;
    let table = ENCODING
        .with(|table| table.borrow_mut().take())
        .unwrap_or_default();
    let entries: Vec<BytesRef<'_>> = table.entries.iter().map(|entry| BytesRef(entry)).collect();
    let mut bytes = postcard::to_stdvec(&entries)?;
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

/// [`to_section`]'s inverse: every path of the decoded value is shared
/// with the table's one copy (a path many actions list is one allocation,
/// as in the planner, crate::shared_path).
fn from_section<T: serde::de::DeserializeOwned>(section: &[u8]) -> Result<T, postcard::Error> {
    let (entries, body) = postcard::take_from_bytes::<Vec<Bytes>>(section)?;
    let paths: Vec<SharedPath> = entries
        .into_iter()
        .map(|entry| SharedPath::from(entry.path()))
        .collect();
    let table = DecodedTable {
        names: vec![None; paths.len()],
        paths,
        lists: Vec::new(),
        shared: Vec::new(),
    };
    let _scope = TableScope;
    DECODING.with(|slot| *slot.borrow_mut() = Some(table));
    postcard::from_bytes(body)
}

/// A decoded path: shared with the section's table, or (outside a table
/// section) its own bytes.
pub(crate) enum PathIn {
    Owned(Vec<u8>),
    Shared(SharedPath),
}

impl<'de> Deserialize<'de> for PathIn {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !decoding() {
            return Bytes::deserialize(deserializer).map(|bytes| PathIn::Owned(bytes.0));
        }
        let index = u32::deserialize(deserializer)?;
        decoded(index, "path", |table, index| {
            table.paths.get(index).cloned().map(PathIn::Shared)
        })
    }
}

impl PathIn {
    fn path(self) -> PathBuf {
        match self {
            PathIn::Owned(bytes) => PathBuf::from(OsString::from_vec(bytes)),
            PathIn::Shared(path) => path.to_path_buf(),
        }
    }
}

/// A path type a decoded [`PathIn`] converts into (a [`SharedPath`] keeps
/// sharing the table's copy).
pub(crate) trait FromPathIn {
    fn from_path_in(path: PathIn) -> Self;
}

impl FromPathIn for PathBuf {
    fn from_path_in(path: PathIn) -> Self {
        path.path()
    }
}

impl FromPathIn for SharedPath {
    fn from_path_in(path: PathIn) -> Self {
        match path {
            PathIn::Owned(bytes) => SharedPath::from(PathBuf::from(OsString::from_vec(bytes))),
            PathIn::Shared(path) => path,
        }
    }
}

/// `PathBuf` as raw bytes.
pub(crate) mod path {
    use super::*;

    pub(crate) fn serialize<S: Serializer, P: AsRef<Path> + ?Sized>(
        value: &P,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        PathRef(value.as_ref()).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>, P: FromPathIn>(
        deserializer: D,
    ) -> Result<P, D::Error> {
        PathIn::deserialize(deserializer).map(P::from_path_in)
    }
}

/// `Option<PathBuf>` as raw bytes.
pub(crate) mod optional_path {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_deref().map(PathRef).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        Option::<PathIn>::deserialize(deserializer).map(|value| value.map(PathIn::path))
    }
}

/// `Option<SharedPath>` as raw bytes: in a section, one table entry for
/// every equal value (an action's console owner, crate::action_console,
/// is one per configured target), decoded shared.
pub(crate) mod optional_shared_path {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<SharedPath>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_ref()
            .map(|path| PathRef(path.as_path()))
            .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SharedPath>, D::Error> {
        Option::<PathIn>::deserialize(deserializer).map(|value| value.map(SharedPath::from_path_in))
    }
}

/// `Vec<PathBuf>` as raw bytes.
pub(crate) mod paths {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &[PathBuf],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(|path| PathRef(path)))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<PathBuf>, D::Error> {
        Vec::<PathIn>::deserialize(deserializer)
            .map(|value| value.into_iter().map(PathIn::path).collect())
    }
}

/// `Vec<SharedPath>` as raw bytes.
pub(crate) mod shared_paths {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &[SharedPath],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(|path| PathRef(path.as_path())))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<SharedPath>, D::Error> {
        Vec::<PathIn>::deserialize(deserializer)
            .map(|value| value.into_iter().map(SharedPath::from_path_in).collect())
    }
}

/// `BTreeSet<PathBuf>` as raw bytes (in set order).
pub(crate) mod path_set {
    use super::*;
    use std::collections::BTreeSet;

    pub(crate) fn serialize<S: Serializer>(
        value: &BTreeSet<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(|path| PathRef(path)))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeSet<PathBuf>, D::Error> {
        Vec::<PathIn>::deserialize(deserializer)
            .map(|value| value.into_iter().map(PathIn::path).collect())
    }
}

/// `Vec<(PathBuf, PathBuf)>` (an action's source inputs) as raw bytes.
pub(crate) mod path_pairs {
    use super::*;

    pub(crate) fn serialize<S: Serializer, P: AsRef<Path>>(
        value: &[(P, P)],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            value
                .iter()
                .map(|(a, b)| (PathRef(a.as_ref()), PathRef(b.as_ref()))),
        )
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>, P: FromPathIn>(
        deserializer: D,
    ) -> Result<Vec<(P, P)>, D::Error> {
        Vec::<(PathIn, PathIn)>::deserialize(deserializer).map(|value| {
            value
                .into_iter()
                .map(|(a, b)| (P::from_path_in(a), P::from_path_in(b)))
                .collect()
        })
    }
}

/// [`crate::action::InputPairs`] as [`path_pairs`] (the same bytes).
pub(crate) mod input_pairs {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &crate::action::InputPairs,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        path_pairs::serialize(value.as_slice(), serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<crate::action::InputPairs, D::Error> {
        path_pairs::deserialize::<D, crate::shared_path::SharedPath>(deserializer).map(Into::into)
    }
}

/// `Vec<(PathBuf, Vec<u8>)>` (parameter files) as raw bytes.
pub(crate) mod path_contents {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &[(PathBuf, Vec<u8>)],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(|(a, b)| (PathRef(a), BytesRef(b))))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<(PathBuf, Vec<u8>)>, D::Error> {
        Vec::<(PathIn, Bytes)>::deserialize(deserializer)
            .map(|value| value.into_iter().map(|(a, b)| (a.path(), b.0)).collect())
    }
}

/// `Vec<(String, Option<PathBuf>)>` (runfiles entries) with raw-byte paths.
/// In a section ([`to_section`], MEM5) a list is written once, by content
/// (an executable's manifest and tree list the same entries; the planner
/// shares one list between them, crate::action::RunfilesEntries), later
/// listings as its index, and each name is an index in the path table;
/// decoded, the listings share one list and every name one `Arc<str>`.
pub(crate) mod entries {
    use super::*;
    use crate::action::RunfilesEntries;
    use std::hash::Hasher;

    /// A name in the section's path table.
    struct NameRef<'a>(&'a str);

    impl Serialize for NameRef<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let index = table_index(self.0.as_bytes()).ok_or_else(|| {
                S::Error::custom("a runfiles name outside a section has no table")
            })?;
            serializer.serialize_u32(index)
        }
    }

    struct NameIn(Arc<str>);

    impl<'de> Deserialize<'de> for NameIn {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let index = u32::deserialize(deserializer)?;
            let name = decoded(index, "name", |table, index| {
                let slot = table.names.get_mut(index)?;
                if slot.is_none() {
                    let bytes = table.paths[index].as_os_str().as_bytes();
                    *slot = Some(Arc::from(std::str::from_utf8(bytes).ok()?));
                }
                slot.clone()
            })?;
            Ok(NameIn(name))
        }
    }

    #[derive(Serialize)]
    enum ListOut<'a> {
        New(Vec<(NameRef<'a>, Option<PathRef<'a>>)>),
        Seen(u32),
    }

    #[derive(Deserialize)]
    enum ListIn {
        New(Vec<(NameIn, Option<PathIn>)>),
        Seen(u32),
    }

    fn content_hash(value: &RunfilesEntries) -> u64 {
        let mut hasher = crate::fast_hash::FxHasher::default();
        hasher.write_usize(value.len());
        for (name, path) in value.iter() {
            hasher.write(name.as_bytes());
            hasher.write_u8(0xff);
            match path {
                Some(path) => hasher.write(path.as_os_str().as_bytes()),
                None => hasher.write_u8(0xfe),
            }
            hasher.write_u8(0xff);
        }
        hasher.finish()
    }

    /// The index of an equal list already written in this section, else
    /// `None` (and `value` is recorded as the next one).
    fn seen(value: &RunfilesEntries) -> Option<u32> {
        ENCODING.with(|table| {
            let mut table = table.borrow_mut();
            let table = table.as_mut().expect("in a section");
            let pointer = Arc::as_ptr(value) as *const u8 as usize;
            if let Some(&index) = table.list_positions.get(&pointer) {
                return Some(index);
            }
            let hash = content_hash(value);
            let equal = table.list_hashes.get(&hash).and_then(|candidates| {
                candidates
                    .iter()
                    .copied()
                    .find(|&index| *table.lists[index as usize] == **value)
            });
            // Every list whose address is remembered is kept alive by the
            // table (`lists` or `kept`), so the address stays that list's.
            match equal {
                Some(index) => {
                    table.kept.push(Arc::clone(value));
                    table.list_positions.insert(pointer, index);
                    Some(index)
                }
                None => {
                    let index = u32::try_from(table.lists.len())
                        .expect("fewer than 2^32 runfiles lists in one section");
                    table.lists.push(Arc::clone(value));
                    table.list_hashes.entry(hash).or_default().push(index);
                    table.list_positions.insert(pointer, index);
                    None
                }
            }
        })
    }

    pub(crate) fn serialize<S: Serializer>(
        value: &RunfilesEntries,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let tabled = ENCODING.with(|table| table.borrow().is_some());
        if !tabled {
            return serializer.collect_seq(
                value
                    .iter()
                    .map(|(name, path)| (&**name, path.as_deref().map(PathRef))),
            );
        }
        match seen(value) {
            Some(index) => ListOut::Seen(index),
            None => ListOut::New(
                value
                    .iter()
                    .map(|(name, path)| (NameRef(name), path.as_deref().map(PathRef)))
                    .collect(),
            ),
        }
        .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<RunfilesEntries, D::Error> {
        if !decoding() {
            return Vec::<(String, Option<PathIn>)>::deserialize(deserializer).map(|value| {
                value
                    .into_iter()
                    .map(|(name, path)| (name.into(), path.map(SharedPath::from_path_in)))
                    .collect()
            });
        }
        match ListIn::deserialize(deserializer)? {
            ListIn::New(value) => {
                let list: RunfilesEntries = value
                    .into_iter()
                    .map(|(name, path)| (name.0, path.map(SharedPath::from_path_in)))
                    .collect();
                DECODING.with(|table| {
                    if let Some(table) = table.borrow_mut().as_mut() {
                        table.lists.push(Arc::clone(&list));
                    }
                });
                Ok(list)
            }
            ListIn::Seen(index) => decoded(index, "runfiles list", |table, index| {
                table.lists.get(index).cloned()
            }),
        }
    }
}

/// A shared `map_each` captured value (crate::snapshot::mapper::
/// SharedValue): in a GROUPS or NODES section each distinct value (by
/// contents) is written once, later occurrences as its index, and decoded
/// once — the decoded mappers of a section share one `Arc` per value.
/// Indices are given after a value's contents were written (so nested
/// shared values are numbered first, as decoding meets them), and depend
/// only on the contents: the same request gives the same bytes however its
/// values were shared in memory. Outside a section a value is written whole.
pub(crate) mod shared_value {
    use super::*;
    use crate::snapshot::mapper::{PortableValue, SharedValue};

    #[derive(Serialize)]
    enum ValueOut<'a> {
        New(&'a PortableValue),
        Seen(u32),
    }

    #[derive(Deserialize)]
    enum ValueIn {
        New(PortableValue),
        Seen(u32),
    }

    /// The index of an equal value already written in this section.
    fn seen(value: &SharedValue) -> Option<u32> {
        ENCODING.with(|table| {
            let mut table = table.borrow_mut();
            let table = table.as_mut().expect("in a section");
            let pointer = Arc::as_ptr(value.value()) as usize;
            if let Some(&index) = table.shared_positions.get(&pointer) {
                return Some(index);
            }
            let index = table
                .shared_hashes
                .get(&value.content_hash())
                .and_then(|candidates| {
                    candidates
                        .iter()
                        .copied()
                        .find(|&index| table.shared[index as usize] == *value)
                })?;
            // Kept alive by the table, so the address stays this value's.
            table.shared_kept.push(value.clone());
            table.shared_positions.insert(pointer, index);
            Some(index)
        })
    }

    /// Record `value`, just written, as the section's next value.
    fn written(value: &SharedValue) {
        ENCODING.with(|table| {
            let mut table = table.borrow_mut();
            let table = table.as_mut().expect("in a section");
            let index = u32::try_from(table.shared.len())
                .expect("fewer than 2^32 captured values in one section");
            table.shared.push(value.clone());
            table
                .shared_hashes
                .entry(value.content_hash())
                .or_default()
                .push(index);
            table
                .shared_positions
                .insert(Arc::as_ptr(value.value()) as usize, index);
        })
    }

    pub(crate) fn serialize<S: Serializer>(
        value: &SharedValue,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let tabled = ENCODING.with(|table| table.borrow().is_some());
        if !tabled {
            return (**value.value()).serialize(serializer);
        }
        match seen(value) {
            Some(index) => ValueOut::Seen(index).serialize(serializer),
            None => {
                let done = ValueOut::New(value.value()).serialize(serializer)?;
                written(value);
                Ok(done)
            }
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SharedValue, D::Error> {
        if !decoding() {
            return PortableValue::deserialize(deserializer).map(SharedValue::new);
        }
        match ValueIn::deserialize(deserializer)? {
            ValueIn::New(value) => {
                let value = SharedValue::new(value);
                DECODING.with(|table| {
                    if let Some(table) = table.borrow_mut().as_mut() {
                        table.shared.push(value.clone());
                    }
                });
                Ok(value)
            }
            ValueIn::Seen(index) => decoded(index, "captured value", |table, index| {
                table.shared.get(index).cloned()
            }),
        }
    }
}

/// `Vec<u8>` as one byte string.
pub(crate) mod bytes {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        BytesRef(value).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>, T: From<Vec<u8>>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        Bytes::deserialize(deserializer).map(|value| T::from(value.0))
    }
}

/// `Vec<(Vec<u8>, Vec<u8>)>` (template substitutions) as byte strings.
pub(crate) mod byte_pairs {
    use super::*;

    type Pairs = Vec<(Vec<u8>, Vec<u8>)>;

    pub(crate) fn serialize<S: Serializer>(
        value: &[(Vec<u8>, Vec<u8>)],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(|(a, b)| (BytesRef(a), BytesRef(b))))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Pairs, D::Error> {
        Vec::<(Bytes, Bytes)>::deserialize(deserializer)
            .map(|value| value.into_iter().map(|(a, b)| (a.0, b.0)).collect())
    }
}

/// The compiled-in blobs an action may embed (crate::action::Action::
/// embedded_inputs), by tag: the tag is the index.
fn embedded_blobs() -> [&'static [u8]; 1] {
    [crate::builtin_tools::GENRULE_SETUP]
}

/// `Vec<(PathBuf, &'static [u8])>` (embedded inputs): each blob as the tag
/// of a compiled-in blob, mapped back to the static bytes when decoded.
pub(crate) mod embedded {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &[(PathBuf, &'static [u8])],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let blobs = embedded_blobs();
        let mut tagged = Vec::with_capacity(value.len());
        for (destination, bytes) in value {
            let tag = blobs
                .iter()
                .position(|blob| *blob == *bytes)
                .ok_or_else(|| {
                    S::Error::custom(format!(
                        "embedded input {} is not a compiled-in blob",
                        destination.display()
                    ))
                })?;
            tagged.push((PathRef(destination), tag as u8));
        }
        serializer.collect_seq(tagged)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<(PathBuf, &'static [u8])>, D::Error> {
        let blobs = embedded_blobs();
        Vec::<(PathIn, u8)>::deserialize(deserializer)?
            .into_iter()
            .map(|(destination, tag)| {
                let blob = blobs.get(usize::from(tag)).copied().ok_or_else(|| {
                    serde::de::Error::custom(format!("unknown embedded input tag {tag}"))
                })?;
                Ok((destination.path(), blob))
            })
            .collect()
    }
}

/// A Starlark `File` value's data (crate::starlark_types::File derives
/// starlark's always-failing `Serialize`, so it is encoded field by field).
pub(crate) mod file {
    use super::*;
    use crate::starlark_types::File;

    pub(crate) fn serialize<S: Serializer>(value: &File, serializer: S) -> Result<S::Ok, S::Error> {
        // Every field by name (no `..`): a new field of File is a compile
        // error here until the encoding carries it (deserialize builds the
        // value with a struct literal, which is exhaustive too).
        let crate::starlark_types::FileData {
            path,
            short_path,
            owner,
            is_source,
            is_directory,
            is_symlink,
        } = &**value;
        (path, short_path, owner, is_source, is_directory, is_symlink).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<File, D::Error> {
        let (path, short_path, owner, is_source, is_directory, is_symlink) =
            <(String, String, String, bool, bool, bool)>::deserialize(deserializer)?;
        Ok(File::new(crate::starlark_types::FileData {
            path,
            short_path,
            owner: owner.into(),
            is_source,
            is_directory,
            is_symlink,
        }))
    }
}

/// An Args `map_each` function (crate::command_line::Mapper): an in-memory
/// Starlark value, encoded as its portable description
/// (crate::snapshot::mapper::MapperRef: the defining `.bzl` module, the
/// function's code location, its defaults and captured values) once
/// planning checked that the description names this very function
/// (crate::snapshot::mapper::settle). A mapper without one makes the
/// request unencodable (the snapshot blocker `map-each-deferred`, PLAN-L2
/// §1b). A decoded mapper's function is resolved by the hit
/// (crate::snapshot::mapper::resolve_request) before anything executes.
pub(crate) mod map_each {
    use super::*;
    use crate::command_line::Mapper;
    use crate::snapshot::mapper::MapperRef;

    thread_local! {
        /// Set while crate::affected digests a planned action.
        static DIGEST_IDENTITY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// `f` with unportable map_each functions serialized by identity.
    pub(crate) fn with_digest_identity<R>(f: impl FnOnce() -> R) -> R {
        let before = DIGEST_IDENTITY.with(|flag| flag.replace(true));
        let result = f();
        DIGEST_IDENTITY.with(|flag| flag.set(before));
        result
    }

    fn digest_identity(mapper: &Mapper) -> Vec<String> {
        let Ok(function) = mapper.function() else {
            // A decoded mapper not resolved yet: its description.
            return vec![format!("{:?}", mapper.portable())];
        };
        let Some(frozen) = function.value().unpack_frozen() else {
            return vec![function.value().to_repr()];
        };
        match starlark::eval::PortableDef::of(frozen) {
            Ok(def) => {
                let mut out = vec![
                    def.file,
                    def.name,
                    def.begin.to_string(),
                    def.end.to_string(),
                ];
                for (name, kind) in def.params {
                    out.push(name);
                    if let starlark::eval::PortableParamKind::Defaulted(value) = kind {
                        out.push(value.to_value().to_repr());
                    }
                }
                for value in def.captured {
                    out.push(value.map_or_else(|| "-".to_owned(), |v| v.to_value().to_repr()));
                }
                out
            }
            Err(_) => vec![frozen.to_value().to_repr()],
        }
    }

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<Mapper>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            None => None::<&MapperRef>.serialize(serializer),
            // Digests (crate::affected): the function's identity (file,
            // name, span) and the repr of its defaults and captured values,
            // whether or not the snapshot described it (alike either way).
            Some(mapper) if DIGEST_IDENTITY.with(std::cell::Cell::get) => {
                Some(digest_identity(mapper)).serialize(serializer)
            }
            Some(mapper) => match mapper.portable() {
                Some(reference) => Some(&**reference).serialize(serializer),
                None => Err(S::Error::custom(
                    "an Args map_each function expands a tree artifact at execution time",
                )),
            },
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Mapper>, D::Error> {
        Option::<MapperRef>::deserialize(deserializer).map(|value| value.map(Mapper::decoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{Action, ActionExtra, Transform, WriteAction};
    use crate::command_line::{
        CommandLineSpec, DeferredVector, Group, Item, ParamFileInfo, ParamFileType, Part,
        VectorShape,
    };
    use crate::label::Label;
    use crate::request::{
        ConfigurationSummary, PlannedPath, PlannedRun, PlannedTest, Produced, RequestCommand,
    };
    use crate::scheduler::{Deferred, DeferredSpec, Dependency, TreeListings};
    use crate::starlark_types::File;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    fn raw(bytes: &[u8]) -> PathBuf {
        PathBuf::from(OsString::from_vec(bytes.to_vec()))
    }

    fn tree() -> File {
        File::new(crate::starlark_types::FileData {
            path: "bazel-out/k8-fastbuild/bin/pkg/dir".into(),
            short_path: "pkg/dir".into(),
            owner: "//pkg:t".into(),
            is_source: false,
            is_directory: true,
            is_symlink: false,
        })
    }

    fn vector(map_each: Option<starlark::values::OwnedFrozenValue>) -> Group {
        Group::Deferred(Arc::new(DeferredVector {
            shape: VectorShape {
                arg_name: Some("--files".into()),
                format_each: Some("f=%s".into()),
                join_with: None,
                uniquify: true,
                ..VectorShape::default()
            },
            items: vec![Item::Strings(vec!["lit".into()]), Item::Directory(tree())],
            map_each: map_each.map(crate::command_line::Mapper::frozen),
            expander: false,
            noop: None,
            mapped: None,
        }))
    }

    fn command_line(map_each: Option<starlark::values::OwnedFrozenValue>) -> Deferred {
        Deferred::new(DeferredSpec::CommandLine {
            spec: CommandLineSpec {
                executable: vec!["/bin/bash".into(), "-c".into(), "true".into()],
                parts: vec![Part {
                    groups: vec![
                        Group::Strings(vec!["--a".into(), "b c".into()]),
                        vector(map_each),
                    ],
                    flag_per_line: false,
                    param: Some(ParamFileInfo {
                        flag_format: "@%s".into(),
                        always: true,
                        file_type: ParamFileType::Shell,
                        flags_only: false,
                    }),
                }],
                primary_output: "bazel-out/k8-fastbuild/bin/pkg/out".into(),
                max_length: crate::command_line::MIN_PARAM_FILE_SIZE,
            },
            progress: "Action pkg/out".into(),
            extra_param_files: vec![(PathBuf::from("pkg/out.runfiles/empty"), Vec::new())],
            mapped_executable: None,
        })
    }

    fn label(text: &str) -> Label {
        Label::parse_canonical(text).unwrap()
    }

    fn produced(real: &str, producer: Option<(&str, usize)>) -> Produced {
        Produced {
            real: PathBuf::from(real),
            producer: producer.map(|(id, index)| (id.to_owned(), index)),
        }
    }

    /// A request with every planned shape: non-UTF-8 paths, an embedded
    /// input, every transform, deferred command lines and writes, the
    /// status placeholders, run plans, tests, diagnostics.
    fn sample() -> PlannedRequest {
        let process = Action {
            id: "//pkg:gen".into(),
            command: "source x; echo hi > $@".into(),
            inputs: vec![
                ((raw(b"/ws/pkg/\xffin")).into(), (raw(b"pkg/\xffin")).into()),
                ("/ws/pkg/b".into(), "pkg/b".into()),
            ]
            .into(),
            outputs: vec![raw(b"bazel-out/k8-fastbuild/bin/pkg/\xfeout")],
            arguments: vec!["x".into()],
            environment: BTreeMap::from([("A".into(), "b".into())]),
            shell_strict: true,
            extra: ActionExtra {
                tree_outputs: BTreeSet::from([PathBuf::from("bazel-out/t")]),
                symlink_outputs: BTreeSet::new(),
                tree_inputs: BTreeSet::from([PathBuf::from("pkg/dir")]),
                source_directories: BTreeSet::from([PathBuf::from("pkg/srcdir")]),
                symlink_inputs: BTreeSet::from([PathBuf::from("pkg/b")]),
                param_files: vec![("pkg/p.params".into(), vec![0, 255, b'\n'])],
                inherited_environment: BTreeSet::from(["PATH".to_owned()]),
                client_environment: BTreeMap::from([("PATH".to_owned(), OsString::from("/x"))]),
                execution_info: BTreeMap::from([("no-remote".into(), String::new())]),
                mnemonic: "Genrule".into(),
                transform: None,
                constant_metadata: vec!["bazel-out/volatile-status.txt".into()],
                java_compile: None,
                aquery: None,
                runfiles_roots: Box::default(),
                owner: Some(
                    "//pkg:gen\0/ws/pkg/BUILD:1:8\0genrule rule\0\x000\0c\0@@platforms//host:host"
                        .into(),
                ),
                progress: Some("Making %{output}".into()),
                path_mapping: Some(Box::new(crate::action::PathMapping {
                    program: Some("bazel-out/cfg/bin/pkg/tool".into()),
                    arguments: Some(vec!["bazel-out/cfg/bin/x".into()]),
                    param_files: vec![("bazel-out/cfg/bin/p.params".into(), vec![b'x'])],
                    replaces: 1,
                    error: Some("map_each failed".into()),
                    write_content: Some(vec![0, 1]),
                    additional_artifacts: vec!["bazel-out/k8/bin/pkg/x.jar".into()],
                    rewrite_jdeps: Some("bazel-out/k8/bin/pkg/x.jdeps".into()),
                    java_flags: Some(vec!["--output".into()]),
                })),
                execution_info_modifiers: Some(vec!["Genrule=+x".to_owned()].into()),
            },
            shell_pad: true,
            executable_file: false,
            execution_info: BTreeSet::from(["local".to_owned()]),
            embedded_inputs: vec![(
                crate::builtin_tools::GENRULE_SETUP_EXEC_PATH.into(),
                crate::builtin_tools::GENRULE_SETUP,
            )],
            remote_unsupported: Some("exec_properties".into()),
            remote_platform: crate::remote_execution::SpawnPlatform {
                combined: vec![("pool".into(), "x".into())],
                label: "//:p".into(),
                exec_properties: Vec::new(),
                remote_execution_properties: "properties {}".into(),
            },
            program: None,
            write: None,
            execution_cancel: None,
        };
        let transform = |id: &str, transform: Transform| PlannedAction {
            action: Action {
                id: id.into(),
                outputs: vec![PathBuf::from(format!("bazel-out/{id}"))],
                extra: ActionExtra {
                    transform: Some(transform),
                    ..ActionExtra::default()
                },
                ..Action::default()
            },
            dependencies: vec![Dependency {
                action_id: "//pkg:gen".into(),
                output_index: 0,
                destination: (raw(b"bazel-out/k8-fastbuild/bin/pkg/\xfeout")).into(),
            }],
            deferred: None,
            groups: Vec::new(),
            groups_at: None,
        };
        let nodes = vec![
            PlannedAction {
                action: process,
                dependencies: Vec::new(),
                deferred: Some(command_line(None)),
                groups: Vec::new(),
                groups_at: None,
            },
            transform(
                "symlink",
                Transform::Symlink {
                    target: "pkg/a".into(),
                    require_executable: true,
                    progress: "Symlinking".into(),
                },
            ),
            transform(
                "template",
                Transform::Template {
                    template: "pkg/t".into(),
                    substitutions: vec![(b"{A}".to_vec(), vec![0xff])],
                    executable: true,
                },
            ),
            transform(
                "keyed",
                Transform::TemplateKeyed {
                    template: "pkg/t".into(),
                    substitutions: vec![(b"{T}".to_vec(), b"1".to_vec())],
                    keyed_substitutions: Vec::new(),
                    executable: false,
                    volatile: true,
                    callback_digest: "f".into(),
                },
            ),
            transform(
                "unsupported",
                Transform::Unsupported {
                    message: "m".into(),
                },
            ),
            transform("build-info", Transform::BuildInfo { volatile: false }),
            transform(
                crate::request::STABLE_STATUS_ID,
                Transform::WorkspaceStatus { volatile: false },
            ),
            transform(
                crate::request::VOLATILE_STATUS_ID,
                Transform::WorkspaceStatus { volatile: true },
            ),
            transform(
                "manifest",
                Transform::RunfilesManifest {
                    entries: vec![
                        ("_main/a".into(), Some(raw(b"pkg/\xffa").into())),
                        ("_main/e".into(), None),
                    ]
                    .into(),
                },
            ),
            transform(
                "tree",
                Transform::RunfilesTree {
                    entries: vec![("_main/a".into(), Some("pkg/a".into()))].into(),
                    manifest: "bazel-out/x.runfiles_manifest".into(),
                    executable: Some("bazel-out/x".into()),
                    create: true,
                },
            ),
            PlannedAction {
                action: Action {
                    id: "write".into(),
                    outputs: vec!["bazel-out/w".into()],
                    write: Some(WriteAction {
                        content: vec![0, 1, 2, 255].into(),
                        executable: true,
                    }),
                    ..Action::default()
                },
                dependencies: Vec::new(),
                deferred: Some(Deferred::new(DeferredSpec::WriteArgs {
                    snapshot: crate::args::ArgsSnapshot {
                        groups: vec![vector(None)],
                        flag_per_line: true,
                        file_type: ParamFileType::Unquoted,
                        param: None,
                    },
                    extra_param_files: Vec::new(),
                    mapped: false,
                })),
                groups: Vec::new(),
                groups_at: None,
            },
        ];
        PlannedRequest {
            skipped: Vec::new(),
            keep_going: None,
            command: RequestCommand::Test {
                build: vec![label("//pkg:t"), label("@@r+//x:y")],
                tests: vec![PlannedTest {
                    label: label("//pkg:t"),
                    display: "//pkg:t".to_owned(),
                    info: crate::test_command::TestRuleInfo {
                        rule_class: "sh_test".into(),
                        size: crate::test_command::TestSize::Small,
                        timeout: crate::test_command::TestTimeout::Short,
                        flaky: true,
                        shard_count: -1,
                        local: false,
                        tags: vec!["unit".into()],
                    },
                    location: Some("/ws/pkg/BUILD:3:8".into()),
                }],
            },
            execute: true,
            nodes,
            requested: vec![(
                label("//pkg:t"),
                produced("bazel-out/t", Some(("//pkg:gen", 0))),
            )],
            aspect_reports: vec![(
                "//pkg:a.bzl%a".into(),
                label("//pkg:t"),
                vec![produced("pkg/src", None)],
            )],
            results: vec![(
                label("//pkg:t"),
                vec![produced("bazel-out/t", Some(("//pkg:gen", 0)))],
            )],
            run_plans: vec![(
                label("//pkg:t"),
                PlannedRun {
                    executable: produced("bazel-out/t.sh", Some(("write", 0))),
                    executable_exec: "bazel-out/k8-fastbuild/bin/pkg/t.sh".into(),
                    executable_short_path: "pkg/t.sh".into(),
                    tree: Some((
                        produced("bazel-out/t.runfiles/MANIFEST", Some(("tree", 0))),
                        PlannedPath("bazel-out/k8-fastbuild/bin/pkg/t.sh.runfiles/MANIFEST".into()),
                    )),
                    entries: Some(vec![
                        ("_main/pkg/a".into(), Some(produced("pkg/a", None))),
                        ("_main/empty".into(), None),
                    ]),
                    settings: crate::runfiles::RunSettings {
                        runfiles_options: Some(crate::runfiles_tree::RunfilesOptions {
                            build_runfile_links: false,
                            enable_runfiles: false,
                            ..Default::default()
                        }),
                        args: vec!["--x".into()],
                        environment: vec![("E".into(), "v".into())],
                        inherited: vec!["HOME".into()],
                        test: true,
                        test_requirements: Some(crate::execution_info::TestRequirements {
                            requirements: vec![("requires-network".into(), String::new())],
                            exec_group: "test".into(),
                        }),
                        run_under_executable: Some("p/runner.sh".into()),
                    },
                    configuration: 0,
                    completion: vec!["write".into(), "tree".into()],
                    coverage: None,
                },
            )],
            configurations: vec![ConfigurationSummary {
                mnemonic: "k8-fastbuild".into(),
                action_env: crate::action_env::ActionEnvironment {
                    fixed: BTreeMap::from([("PATH".into(), "/bin".into())]),
                    inherited: BTreeSet::from(["LD_LIBRARY_PATH".into()]),
                },
                test_env: crate::action_env::ActionEnvironment::default(),
            }],
            warnings: vec!["w \u{1}".into()],
            errors: vec!["e".into()],
            build_info: vec!["keyed".into()],
            bep: crate::bep::plan::BepPlan {
                configurations: vec![crate::bep::plan::BepConfiguration {
                    id: "abc".into(),
                    mnemonic: "k8-fastbuild".into(),
                    platform_name: "k8".into(),
                    cpu: "k8".into(),
                    make_variables: vec![("BINDIR".into(), "bazel-out/k8-fastbuild/bin".into())],
                    is_tool: false,
                }],
                targets: vec![crate::bep::plan::BepTarget {
                    compatibility: Default::default(),
                    label: "//pkg:t".into(),
                    kind: "sh_test rule".into(),
                    tags: vec!["unit".into()],
                    completion_tags: vec!["small".into(), "unit".into()],
                    test: Some(("SMALL".into(), 60)),
                    configuration: 0,
                    output_mnemonic: Some("k8-fastbuild".into()),
                    groups: vec![("default".into(), vec![0])],
                }],
            },
        }
    }

    /// What an expansion produced: arguments, parameter files, written bytes.
    type Expansion = (Vec<String>, Vec<(PathBuf, Vec<u8>)>, Vec<u8>);

    /// Expand a deferred completion against one listing.
    fn applied(deferred: &Deferred, write: bool) -> Expansion {
        let listings: TreeListings = BTreeMap::from([(
            PathBuf::from(&tree().path),
            vec![PathBuf::from("a.txt"), PathBuf::from("sub/b.txt")],
        )]);
        let mut action = Action {
            write: write.then(|| WriteAction {
                content: Vec::new().into(),
                executable: false,
            }),
            ..Action::default()
        };
        deferred.apply(&listings, &mut action).unwrap();
        (
            action.arguments.into_iter().map(String::from).collect(),
            action.extra.param_files,
            action
                .write
                .map(|write| write.content.to_vec())
                .unwrap_or_default(),
        )
    }

    #[test]
    fn every_planned_shape_round_trips_byte_for_byte() {
        let request = sample();
        let bytes = encode(&request).unwrap();
        assert_eq!(encode(&request).unwrap(), bytes, "deterministic");
        let decoded = decode(&bytes).unwrap();
        assert_eq!(encode(&decoded).unwrap(), bytes, "re-encoded");
        let process = &decoded.nodes[0].action;
        assert_eq!(
            process.inputs[0],
            (raw(b"/ws/pkg/\xffin").into(), raw(b"pkg/\xffin").into())
        );
        assert_eq!(
            process.outputs,
            [raw(b"bazel-out/k8-fastbuild/bin/pkg/\xfeout")]
        );
        assert_eq!(process.extra.param_files[0].1, [0, 255, b'\n']);
        // The embedded input is the compiled-in blob.
        assert_eq!(
            process.embedded_inputs[0].1,
            crate::builtin_tools::GENRULE_SETUP
        );
        // Client environment values are never encoded (finalize resolves them).
        assert!(process.extra.client_environment.is_empty());
        assert_eq!(
            process.extra.inherited_environment,
            request.nodes[0].action.extra.inherited_environment
        );
        assert_eq!(decoded.command, request.command);
        assert_eq!(decoded.requested, request.requested);
        assert_eq!(decoded.aspect_reports, request.aspect_reports);
        assert_eq!(decoded.run_plans, request.run_plans);
        assert_eq!(decoded.configurations, request.configurations);
        assert_eq!(decoded.warnings, request.warnings);
        assert_eq!(decoded.errors, request.errors);
        assert_eq!(decoded.build_info, request.build_info);
        assert_eq!(decoded.bep, request.bep);
        assert_eq!(decoded.results, request.results);
        assert!(decoded.execute);
        // The decoded completions expand exactly like the planned ones.
        for (index, write) in [(0, false), (10, true)] {
            assert_eq!(
                applied(decoded.nodes[index].deferred.as_ref().unwrap(), write),
                applied(request.nodes[index].deferred.as_ref().unwrap(), write)
            );
        }
        let (arguments, param_files, _) =
            applied(decoded.nodes[0].deferred.as_ref().unwrap(), false);
        assert_eq!(arguments, ["@bazel-out/k8-fastbuild/bin/pkg/out-0.params"]);
        assert_eq!(
            String::from_utf8_lossy(&param_files[0].1),
            "--a\n'b c'\n--files\n'f=lit'\n'f=bazel-out/k8-fastbuild/bin/pkg/dir/a.txt'\n'f=bazel-out/k8-fastbuild/bin/pkg/dir/sub/b.txt'\n"
        );
        assert_eq!(
            param_files[1],
            (PathBuf::from("pkg/out.runfiles/empty"), Vec::new())
        );
    }

    #[test]
    fn large_plans_encode_in_fixed_chunks_and_decode_them_in_parallel() {
        let mut request = sample();
        let node = request.nodes[10].clone();
        request.nodes = (0..2 * CHUNK + 5)
            .map(|index| {
                let mut node = node.clone();
                node.action.id = format!("//pkg:w#{index}");
                node.action.write = Some(WriteAction {
                    content: vec![b'x'; 2048].into(),
                    executable: false,
                });
                node
            })
            .collect();
        let bytes = encode(&request).unwrap();
        let sections = sections(&bytes).unwrap();
        assert_eq!(sections.nodes.len(), 3);
        assert!(
            sections
                .nodes
                .iter()
                .map(|chunk| chunk.len())
                .sum::<usize>()
                >= PARALLEL_DECODE_BYTES
        );
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.nodes.len(), 2 * CHUNK + 5);
        assert_eq!(
            decoded.nodes[2 * CHUNK + 4].action.id,
            format!("//pkg:w#{}", 2 * CHUNK + 4)
        );
        assert_eq!(encode(&decoded).unwrap(), bytes);
    }

    /// The chunk work runs on at most [`MAX_THREADS`] threads, results in
    /// item order; a panicking item is a `None`, never a crash.
    #[test]
    fn chunk_work_runs_on_a_bounded_number_of_threads() {
        let items: Vec<usize> = (0..64).collect();
        let threads = Mutex::new(std::collections::HashSet::new());
        let results = on_threads(&items, |item| {
            threads.lock().unwrap().insert(std::thread::current().id());
            std::thread::sleep(Duration::from_millis(2));
            assert_ne!(*item, 13, "item 13 panics");
            item * 2
        });
        let used = threads.lock().unwrap().len();
        assert!((1..=MAX_THREADS).contains(&used), "{used} threads");
        for (index, result) in results.iter().enumerate() {
            if index == 13 {
                assert!(result.is_none());
            } else {
                assert_eq!(*result, Some(index * 2));
            }
        }
        assert!(on_threads(&[] as &[usize], |item| *item).is_empty());
    }

    /// The round trip's section-by-section check sees any difference.
    #[test]
    fn the_round_trip_check_compares_every_section() {
        let mut request = sample();
        let bytes = encode(&request).unwrap();
        assert!(encodes_to(&request, &bytes).unwrap());
        request.warnings.push("another".into());
        assert!(!encodes_to(&request, &bytes).unwrap());
        let mut request = sample();
        request.nodes[3].action.id.push('x');
        assert!(!encodes_to(&request, &bytes).unwrap());
        let mut request = sample();
        request.nodes.pop();
        assert!(!encodes_to(&request, &bytes).unwrap());
    }

    #[test]
    fn damaged_encodings_are_refused() {
        let bytes = encode(&sample()).unwrap();
        assert!(decode(b"BZRSPLN0").unwrap_err().contains("bad magic"));
        assert!(
            decode(&bytes[..bytes.len() - 1])
                .unwrap_err()
                .contains("truncated")
        );
        let mut other = bytes.clone();
        other[8..12].copy_from_slice(&(FORMAT + 1).to_le_bytes());
        assert!(decode(&other).unwrap_err().contains("format"));
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode(&trailing).unwrap_err().contains("trailing"));
        // A damaged action chunk fails to decode, never panics.
        let mut damaged = bytes.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 0xff;
        let _ = decode(&damaged);
    }

    /// A Starlark `map_each` stays an in-memory value: the request cannot
    /// be encoded, and the action is a snapshot blocker.
    #[test]
    fn a_map_each_makes_the_request_unencodable() {
        let frozen = starlark::environment::Module::with_temp_heap(|module| {
            {
                let mut eval = starlark::eval::Evaluator::new(&module);
                let ast = starlark::syntax::AstModule::parse(
                    "m.bzl",
                    "def f(x):\n    return x.path\n".to_owned(),
                    &starlark::syntax::Dialect::Standard,
                )
                .unwrap();
                eval.eval_module(ast, &starlark::environment::Globals::standard())
                    .unwrap();
            }
            module.freeze()
        })
        .unwrap();
        let mut request = sample();
        request.nodes[0].deferred = Some(command_line(Some(frozen.get("f").unwrap())));
        assert!(request.nodes[0].deferred.as_ref().unwrap().uses_map_each());
        let error = encode(&request).unwrap_err().to_string();
        assert!(
            error.contains("//pkg:gen") && error.contains("map_each"),
            "{error}"
        );
        let blockers = request.blockers();
        assert!(blockers.iter().any(
            |blocker| blocker.taint == crate::observed_fs::Taint::MapEach
                && blocker.detail == "//pkg:gen"
        ));
        assert!(blockers.iter().any(|blocker| blocker.taint
            == crate::observed_fs::Taint::BuildInfo
            && blocker.detail == "keyed"));
    }

    /// integration-22: what parity-ts added to planned actions survives the
    /// codec — an unresolved symlink artifact output and its
    /// UnresolvedSymlinkAction transform, a tree passed unexpanded to a
    /// DirectoryExpander map_each (Item::Unexpanded, the `expander` flag) and
    /// File's `is_symlink` — so a hit plans what the full analysis planned.
    /// (A retained map_each closure keeps the request unencodable, like a
    /// frozen one: [`a_map_each_makes_the_request_unencodable`].)
    #[test]
    fn unresolved_symlinks_and_unexpanded_trees_survive_the_codec() {
        let mut request = sample();
        let link = PathBuf::from("bazel-out/k8-fastbuild/bin/pkg/link");
        request.nodes.push(PlannedAction {
            action: Action {
                id: "//pkg:link".into(),
                outputs: vec![link.clone()],
                extra: ActionExtra {
                    symlink_outputs: BTreeSet::from([link.clone()]),
                    mnemonic: "UnresolvedSymlink".into(),
                    transform: Some(Transform::UnresolvedSymlink {
                        target: "../x/y".into(),
                        target_type: crate::action::SymlinkTargetType::Directory,
                        progress: "Creating symlink link".into(),
                    }),
                    ..ActionExtra::default()
                },
                ..Action::default()
            },
            dependencies: Vec::new(),
            deferred: None,
            groups: Vec::new(),
            groups_at: None,
        });
        request.nodes.push(PlannedAction {
            action: Action {
                id: "//pkg:unexpanded".into(),
                outputs: vec!["bazel-out/u".into()],
                write: Some(WriteAction {
                    content: Vec::new().into(),
                    executable: false,
                }),
                ..Action::default()
            },
            dependencies: Vec::new(),
            deferred: Some(Deferred::new(DeferredSpec::WriteArgs {
                snapshot: crate::args::ArgsSnapshot {
                    groups: vec![Group::Deferred(Arc::new(DeferredVector {
                        shape: VectorShape::default(),
                        items: vec![Item::Unexpanded(tree())],
                        map_each: None,
                        expander: true,
                        noop: None,
                        mapped: None,
                    }))],
                    flag_per_line: false,
                    file_type: ParamFileType::Unquoted,
                    param: None,
                },
                extra_param_files: Vec::new(),
                mapped: false,
            })),
            groups: Vec::new(),
            groups_at: None,
        });
        let bytes = encode(&request).unwrap();
        let decoded = decode(&bytes).unwrap();
        assert_eq!(encode(&decoded).unwrap(), bytes, "re-encoded");
        let count = decoded.nodes.len();
        let extra = &decoded.nodes[count - 2].action.extra;
        assert_eq!(extra.symlink_outputs, BTreeSet::from([link]));
        assert!(matches!(
            &extra.transform,
            Some(Transform::UnresolvedSymlink {
                target,
                target_type: crate::action::SymlinkTargetType::Directory,
                progress,
            }) if target == "../x/y" && progress == "Creating symlink link"
        ));
        let Some(DeferredSpec::WriteArgs { snapshot, .. }) =
            decoded.nodes[count - 1].deferred.as_ref().map(|d| &*d.0)
        else {
            panic!("the write keeps its deferred Args");
        };
        let [Group::Deferred(vector)] = snapshot.groups.as_slice() else {
            panic!("one deferred vector");
        };
        assert!(vector.expander && vector.map_each.is_none());
        assert!(matches!(vector.items.as_slice(), [Item::Unexpanded(file)] if *file == tree()));
        // File's every field, `is_symlink` included.
        #[derive(Serialize, Deserialize)]
        struct Wrapped(#[serde(with = "super::file")] File);
        let symlink = File::new(crate::starlark_types::FileData {
            path: "bazel-out/k8-fastbuild/bin/pkg/link".into(),
            short_path: "pkg/link".into(),
            owner: "//pkg:link".into(),
            is_source: false,
            is_directory: false,
            is_symlink: true,
        });
        let encoded = postcard::to_stdvec(&Wrapped(symlink.clone())).unwrap();
        let Wrapped(back) = postcard::from_bytes(&encoded).unwrap();
        assert!(back == symlink && back.is_symlink);
    }

    /// The bound attributes of a replay record (crate::snapshot::replay)
    /// round-trip through postcard (L2-W5 saves them).
    #[test]
    fn attribute_values_round_trip() {
        use crate::custom_rule::AttrValue;
        let values = vec![
            AttrValue::String("s".into()),
            AttrValue::Strings(vec!["a".into(), "b".into()]),
            AttrValue::StringListDict(vec![("k".into(), vec!["v".into()])]),
            AttrValue::StringDict(vec![("k".into(), "v".into())]),
            AttrValue::Int(-3),
            AttrValue::Bool(true),
            AttrValue::Label(Some("@@r+//p:t".into())),
            AttrValue::Label(None),
            AttrValue::Labels(vec!["//p:t".into()]),
            AttrValue::Output(Some("o".into())),
            AttrValue::Outputs(Vec::new()),
            AttrValue::Ints(vec![1, 2]),
            AttrValue::LabelKeyedStringDict(vec![("//p:t".into(), "v".into())]),
            AttrValue::StringKeyedLabelDict(vec![("k".into(), "//p:t".into())]),
            AttrValue::LabelListDict(vec![("k".into(), vec!["//p:t".into()])]),
        ];
        let bytes = postcard::to_stdvec(&values).unwrap();
        assert_eq!(
            postcard::from_bytes::<Vec<AttrValue>>(&bytes).unwrap(),
            values
        );
    }

    /// A shared input group below `root` (PA-1, crate::scheduler::InputGroup):
    /// planted sources (one non-UTF-8), a generated tree input, a
    /// constant-metadata input, an empty file, and a source planting
    /// dropped; `tag` makes groups of one root differ.
    fn input_group(root: &str, tag: &str) -> Arc<InputGroup> {
        let below = |rest: &[u8]| {
            let mut bytes = format!("{root}/").into_bytes();
            bytes.extend_from_slice(rest);
            raw(&bytes)
        };
        let mut group = InputGroup {
            root: root.into(),
            runfiles: true,
            inputs: vec![
                (
                    (raw(b"/ws/tools/\xffdata")).into(),
                    (below(b"_main/tools/\xffdata")).into(),
                ),
                (
                    (PathBuf::from(format!("/ws/tools/{tag}"))).into(),
                    (below(format!("_main/tools/{tag}").as_bytes())).into(),
                ),
            ],
            dependencies: vec![Dependency {
                action_id: "//pkg:gen".into(),
                output_index: 0,
                destination: below(b"_main/pkg/dir").into(),
            }],
            tree_inputs: vec![below(b"_main/pkg/dir")],
            symlink_inputs: Vec::new(),
            constant_metadata: vec![below(b"_main/tools/\xffdata")],
            empty_files: vec![below(b"_main/tools/__init__.py")],
            sources: vec![
                raw(b"/ws/tools/\xffdata").into(),
                PathBuf::from(format!("/ws/tools/{tag}")).into(),
                PathBuf::from("/ws/unplanted").into(),
            ],
            valid: false,
        };
        group.valid = group.listed_valid();
        assert!(group.valid, "{group:?}");
        Arc::new(group)
    }

    /// A process action holding `groups` (in this order).
    fn holder(index: usize, groups: &[&Arc<InputGroup>]) -> PlannedAction {
        PlannedAction {
            action: Action {
                id: format!("//pkg:h#{index}"),
                command: "cat tool.runfiles/_main/tools/data > out".into(),
                outputs: vec![PathBuf::from(format!("bazel-out/h{index}.out"))],
                shell_strict: true,
                ..Action::default()
            },
            dependencies: Vec::new(),
            deferred: None,
            groups: groups.iter().map(|group| Arc::clone(group)).collect(),
            groups_at: None,
        }
    }

    /// The sample with `nodes` instead of its actions.
    fn with_nodes(nodes: Vec<PlannedAction>) -> PlannedRequest {
        PlannedRequest { nodes, ..sample() }
    }

    /// The decoded GROUPS table of an encoding.
    fn table(bytes: &[u8]) -> Vec<Arc<InputGroup>> {
        decode_groups(sections(bytes).unwrap().groups).unwrap()
    }

    /// PA-1 x L2-W4: each shared input group is encoded once (GROUPS, in
    /// first-seen order) and every holder indexes it; decoded, the holders
    /// share one `Arc` per group in their own group order, the flag is
    /// recomputed, and every node lists exactly what it listed before.
    #[test]
    fn shared_input_groups_encode_once_and_decode_shared() {
        let (tool, other) = (
            input_group("tool.runfiles", "a"),
            input_group("other.runfiles", "b"),
        );
        let mut nodes = sample().nodes;
        nodes.push(holder(0, &[&tool]));
        nodes.push(holder(1, &[&other, &tool]));
        nodes.push(holder(2, &[&tool]));
        let request = with_nodes(nodes);
        let (bytes, stats) = encode_with_stats(&request).unwrap();
        assert_eq!(encode(&request).unwrap(), bytes, "deterministic");
        assert_eq!((stats.groups, table(&bytes).len()), (2, 2));
        // First-seen order: `tool` (holder 0), then `other` (holder 1).
        assert!(same_group(&table(&bytes)[0], &tool));
        assert!(same_group(&table(&bytes)[1], &other));
        let decoded = decode(&bytes).unwrap();
        assert_eq!(encode(&decoded).unwrap(), bytes, "re-encoded");
        assert!(encodes_to(&decoded, &bytes).unwrap());
        let held = |index: usize| &decoded.nodes[request.nodes.len() - 3 + index].groups;
        assert_eq!(held(0).len(), 1);
        assert_eq!(held(1).len(), 2);
        assert!(Arc::ptr_eq(&held(0)[0], &held(1)[1]));
        assert!(Arc::ptr_eq(&held(0)[0], &held(2)[0]));
        assert!(!Arc::ptr_eq(&held(1)[0], &held(1)[1]));
        // One Arc per group: the table is gone, its holders keep it.
        assert_eq!(Arc::strong_count(&held(0)[0]), 3);
        assert_eq!(Arc::strong_count(&held(1)[0]), 1);
        assert!(same_group(&held(1)[0], &other) && same_group(&held(1)[1], &tool));
        assert!(held(0)[0].valid && held(1)[0].valid);
        // Every node's listed form (its inputs, dependencies, tree and
        // constant-metadata inputs, empty files) is the planned one's.
        for (planned, decoded) in request.nodes.iter().zip(&decoded.nodes) {
            assert_eq!(
                postcard::to_stdvec(&planned.flattened()).unwrap(),
                postcard::to_stdvec(&decoded.flattened()).unwrap(),
                "{}",
                planned.action.id
            );
            assert!(decoded.flattened().groups.is_empty());
        }
        // The nodes without groups encode as before plus an empty index list.
        assert!(
            decoded.nodes[..request.nodes.len() - 3]
                .iter()
                .all(|node| node.groups.is_empty())
        );
    }

    /// Formats 10 and 11: a node holding a shared run (not a runfiles tree)
    /// in the middle of its own inputs beside a tool's runfiles tree
    /// round-trips with its `groups_at` and lists exactly what it listed;
    /// a decoded node whose run there holds a tree input is an error.
    #[test]
    fn a_shared_run_beside_a_runfiles_tree_round_trips() {
        let tool = input_group("tool.runfiles", "a");
        let run = Arc::new(InputGroup {
            root: PathBuf::new(),
            runfiles: false,
            inputs: vec![
                (
                    PathBuf::from("/rt/lib/a.py").into(),
                    PathBuf::from("rt/lib/a.py").into(),
                ),
                (
                    PathBuf::from("/rt/lib/b.py").into(),
                    PathBuf::from("rt/lib/b.py").into(),
                ),
            ],
            dependencies: vec![Dependency {
                action_id: "//pkg:gen".into(),
                output_index: 0,
                destination: PathBuf::from("rt/gen.py").into(),
            }],
            tree_inputs: Vec::new(),
            symlink_inputs: Vec::new(),
            constant_metadata: Vec::new(),
            empty_files: Vec::new(),
            sources: vec![
                PathBuf::from("/rt/lib/a.py").into(),
                PathBuf::from("/rt/lib/b.py").into(),
            ],
            valid: true,
        });
        let mut node = holder(0, &[&run, &tool]);
        node.action.inputs = vec![
            (
                PathBuf::from("/rt/bin/py").into(),
                PathBuf::from("rt/bin/py").into(),
            ),
            (
                PathBuf::from("/ws/pkg/src.py").into(),
                PathBuf::from("pkg/src.py").into(),
            ),
        ]
        .into();
        node.groups_at = Some(crate::scheduler::GroupsAt {
            inputs: 1,
            dependencies: 0,
        });
        let mut nodes = sample().nodes;
        nodes.push(node);
        let request = with_nodes(nodes);
        let bytes = encode(&request).unwrap();
        let decoded = decode(&bytes).unwrap();
        assert!(encodes_to(&decoded, &bytes).unwrap());
        let (planned, held) = (request.nodes.last().unwrap(), decoded.nodes.last().unwrap());
        assert_eq!(held.groups_at, planned.groups_at);
        assert_eq!(
            postcard::to_stdvec(&planned.flattened()).unwrap(),
            postcard::to_stdvec(&held.flattened()).unwrap()
        );
        let listed: Vec<String> = held
            .inputs()
            .map(|(_, destination)| destination.display().to_string())
            .collect();
        assert_eq!(
            listed[..4],
            ["rt/bin/py", "rt/lib/a.py", "rt/lib/b.py", "pkg/src.py"]
        );
        assert!(
            listed[4..]
                .iter()
                .all(|path| path.starts_with("tool.runfiles/"))
        );
        // A run in the middle must be listable there.
        let mut bad = (*run).clone();
        bad.tree_inputs = vec![PathBuf::from("rt/lib/a.py")];
        let mut nodes = sample().nodes;
        let mut node = request.nodes.last().unwrap().clone();
        node.groups = vec![Arc::new(bad), Arc::clone(&tool)];
        nodes.push(node);
        let error = decode(&encode(&with_nodes(nodes)).unwrap()).unwrap_err();
        assert!(
            error.contains("lists its shared input groups at"),
            "{error}"
        );
    }

    /// The encoding grows with the DISTINCT groups, not with their holders:
    /// one more holder of a group costs its one-byte index, one more
    /// distinct group costs the group.
    #[test]
    fn encoded_size_grows_with_distinct_groups_not_holders() {
        let tool = input_group("tool.runfiles", "a");
        let size = |holders: usize, groups: &[&Arc<InputGroup>]| {
            encode(&with_nodes(
                (0..holders).map(|index| holder(index, groups)).collect(),
            ))
            .unwrap()
            .len()
        };
        // A GROUPS section's growth by these groups (their paths in its
        // table, MEM5).
        let groups_bytes = |groups: &[&InputGroup]| {
            to_section(&table_of(groups)).unwrap().len() - to_section(&table_of(&[])).unwrap().len()
        };
        let group_bytes = groups_bytes(&[&tool]);
        assert!(group_bytes > 100, "{group_bytes}");
        // Without groups, with one group held by 1 and by 100 actions.
        let (bare_1, bare_100) = (size(1, &[]), size(100, &[]));
        let (held_1, held_100) = (size(1, &[&tool]), size(100, &[&tool]));
        assert_eq!(held_1 - bare_1, group_bytes + 1);
        assert_eq!(held_100 - bare_100, group_bytes + 100);
        // A second distinct group (same shape, other content).
        let other = input_group("tool.runfiles", "b");
        let two = encode(&with_nodes(
            (0..100)
                .map(|index| holder(index, &[if index % 2 == 0 { &tool } else { &other }]))
                .collect(),
        ))
        .unwrap();
        assert_eq!(table(&two).len(), 2);
        assert_eq!(two.len() - bare_100, groups_bytes(&[&tool, &other]) + 100);
        assert!(groups_bytes(&[&tool, &other]) > group_bytes);
    }

    /// MEM5: a path many actions of one NODES section list is encoded once
    /// (the section's path table) and decoded as one shared allocation; a
    /// path index outside the table is refused; outside a section paths
    /// stay byte strings.
    #[test]
    fn section_paths_are_tabled_once_and_decode_shared() {
        let shared = raw(b"/ws/\xffshared/input.rs");
        let reader = |index: usize| {
            let mut node = holder(index, &[]);
            node.action.inputs = vec![
                (shared.clone().into(), PathBuf::from("src/input.rs").into()),
                (
                    PathBuf::from(format!("/ws/own{index}")).into(),
                    PathBuf::from(format!("own{index}")).into(),
                ),
            ]
            .into();
            node
        };
        let size = |count: usize| encode(&with_nodes((0..count).map(reader).collect())).unwrap();
        let (one, hundred) = (size(1), size(100));
        let once = |bytes: &[u8]| {
            bytes
                .windows(b"\xffshared/input.rs".len())
                .filter(|window| *window == b"\xffshared/input.rs")
                .count()
        };
        assert_eq!((once(&one), once(&hundred)), (1, 1));
        let decoded = decode(&hundred).unwrap();
        assert_eq!(encode(&decoded).unwrap(), hundred);
        let first = &decoded.nodes[0].action.inputs[0];
        assert_eq!(first.0.as_path(), shared.as_path());
        for node in &decoded.nodes {
            let input = &node.action.inputs[0];
            assert!(std::ptr::eq(input.0.as_path(), first.0.as_path()));
            assert!(std::ptr::eq(input.1.as_path(), first.1.as_path()));
        }
        // Outside a section (no table) a path is its bytes.
        let plain = postcard::to_stdvec(&reader(0)).unwrap();
        assert_eq!(once(&plain), 1);
        let back: PlannedAction = postcard::from_bytes(&plain).unwrap();
        assert_eq!(back.action.inputs, reader(0).action.inputs);
        // An index past the table.
        let mut table_of_one = to_section(&vec![PathRef(Path::new("a"))]).unwrap();
        assert_eq!(table_of_one, [1, 1, b'a', 1, 0]);
        *table_of_one.last_mut().unwrap() = 1;
        assert!(from_section::<Vec<PathIn>>(&table_of_one).is_err());
    }

    /// MEM5: in a section a runfiles entry list is written once by content
    /// (the same list, or an equal one, again is its index) and its names
    /// are path-table indices; decoded, the listings share one list and
    /// each name one allocation.
    #[test]
    fn runfiles_lists_are_written_once_per_section() {
        let entries = |tag: &str| -> crate::action::RunfilesEntries {
            vec![
                ("_main/\u{e9}name".into(), Some(raw(b"pkg/\xffa").into())),
                (format!("_main/{tag}").into(), None),
            ]
            .into()
        };
        let shared = entries("same");
        let transform = |id: &str, transform: Transform| PlannedAction {
            action: Action {
                id: id.into(),
                outputs: vec![PathBuf::from(format!("bazel-out/{id}"))],
                extra: ActionExtra {
                    transform: Some(transform),
                    ..ActionExtra::default()
                },
                ..Action::default()
            },
            dependencies: Vec::new(),
            deferred: None,
            groups: Vec::new(),
            groups_at: None,
        };
        let manifest = |id: &str, entries: crate::action::RunfilesEntries| {
            transform(id, Transform::RunfilesManifest { entries })
        };
        let tree = |id: &str, entries: crate::action::RunfilesEntries| {
            transform(
                id,
                Transform::RunfilesTree {
                    entries,
                    manifest: "bazel-out/x.runfiles_manifest".into(),
                    executable: None,
                    create: true,
                },
            )
        };
        let nodes = vec![
            manifest("m1", Arc::clone(&shared)),
            tree("t1", Arc::clone(&shared)),
            manifest("m2", entries("same")),
            manifest("m3", entries("other")),
        ];
        let bytes = encode(&with_nodes(nodes)).unwrap();
        let count = |needle: &[u8]| {
            bytes
                .windows(needle.len())
                .filter(|window| *window == needle)
                .count()
        };
        assert_eq!(count("\u{e9}name".as_bytes()), 1);
        assert_eq!((count(b"_main/same"), count(b"_main/other")), (1, 1));
        let decoded = decode(&bytes).unwrap();
        assert_eq!(encode(&decoded).unwrap(), bytes);
        let list = |index: usize| match &decoded.nodes[index].action.extra.transform {
            Some(Transform::RunfilesManifest { entries })
            | Some(Transform::RunfilesTree { entries, .. }) => Arc::clone(entries),
            other => panic!("{other:?}"),
        };
        assert!(Arc::ptr_eq(&list(0), &list(1)) && Arc::ptr_eq(&list(0), &list(2)));
        assert_eq!(list(0), shared);
        assert_eq!(list(3), entries("other"));
        assert!(Arc::ptr_eq(&list(0)[0].0, &list(3)[0].0));
        // Outside a section the list is its entries, as before.
        let plain = postcard::to_stdvec(&manifest("m", Arc::clone(&shared))).unwrap();
        let back: PlannedAction = postcard::from_bytes(&plain).unwrap();
        assert!(matches!(
            back.action.extra.transform,
            Some(Transform::RunfilesManifest { entries }) if entries == shared
        ));
    }

    /// MEM5: a stored plan decodes section by section from its frames, to
    /// the same request as the whole inflated plan; a plan whose frames do
    /// not follow its sections, an uncompressed one and a damaged one decode
    /// (or fail) as the whole plan does.
    #[test]
    fn stored_plans_decode_section_by_section() {
        use crate::snapshot::format::{assemble_compressed, compress_part, compress_plan};
        let tool = input_group("tool.runfiles", "a");
        let held = [&tool];
        let mut nodes: Vec<PlannedAction> = (0..2 * CHUNK + 3)
            .map(|index| holder(index, if index % 3 == 0 { &held[..] } else { &[] }))
            .collect();
        nodes.extend(sample().nodes);
        let request = with_nodes(nodes);
        let bytes = encode(&request).unwrap();
        let (parts, _) = encode_parts_with(&request, compress_part).unwrap();
        let stored = assemble_compressed(parts);
        let never = AtomicBool::new(false);
        let (decoded, size) = decode_stored(&stored, &never).unwrap();
        assert_eq!(size, bytes.len());
        assert_eq!(encode(&decoded).unwrap(), bytes);
        // Whole-plan frames (not on section boundaries) and no compression.
        for other in [compress_plan(&bytes), bytes.clone()] {
            let (decoded, size) = decode_stored(&other, &never).unwrap();
            assert_eq!(
                (encode(&decoded).unwrap(), size),
                (bytes.clone(), bytes.len())
            );
        }
        // Cancelled before the chunks.
        assert_eq!(
            decode_stored(&stored, &AtomicBool::new(true))
                .err()
                .as_deref(),
            Some(CANCELLED)
        );
        // A damaged frame, a truncated frame table.
        let mut damaged = stored.clone();
        let last = damaged.len() - 2;
        damaged[last] ^= 0xff;
        assert!(decode_stored(&damaged, &never).is_err());
        assert!(decode_stored(&stored[..stored.len() - 1], &never).is_err());
    }

    /// A section compressed as it is encoded is stored exactly as the
    /// whole encoding compressed afterwards (DERIVE, INDEX).
    #[test]
    fn compressed_encoding_is_the_stored_encoding() {
        use crate::snapshot::format::compress_plan;
        let large: Vec<(u32, String)> = (0..400_000u32)
            .map(|index| {
                (
                    index,
                    format!("bazel-out/k8/bin/pkg{}/file{index}.o", index % 97),
                )
            })
            .collect();
        for value in [Vec::new(), vec![(1, "a".to_owned())], large] {
            assert_eq!(
                encode_compressed(&value).unwrap(),
                compress_plan(&postcard::to_stdvec(&value).unwrap())
            );
        }
    }

    /// The streamed encoding (the analysis snapshot's save): its frames
    /// inflate to exactly the encoding, decode section by section to the
    /// same request, and are the same on every run, at any frame size
    /// (a frame smaller than a path table or a chunk, one larger than the
    /// whole plan).
    #[test]
    fn framed_parts_inflate_to_the_encoding() {
        use crate::snapshot::format::{assemble_compressed, decompress_plan, deflate};
        let tool = input_group("tool.runfiles", "a");
        let held = [&tool];
        let mut nodes: Vec<PlannedAction> = (0..2 * CHUNK + 3)
            .map(|index| holder(index, if index % 3 == 0 { &held[..] } else { &[] }))
            .collect();
        nodes.extend(sample().nodes);
        let request = with_nodes(nodes);
        let bytes = encode(&request).unwrap();
        let never = AtomicBool::new(false);
        for frame in [1, 7, 4096, 1 << 30] {
            let (parts, stats) = encode_parts_framed(&request, frame, deflate).unwrap();
            assert_eq!(stats.bytes, bytes.len());
            assert!(
                parts
                    .iter()
                    .flatten()
                    .all(|(raw, _)| 0 < *raw && *raw <= frame)
            );
            let stored = assemble_compressed(parts);
            assert_eq!(
                decompress_plan(stored.clone()).unwrap(),
                bytes,
                "frame {frame}"
            );
            let (decoded, size) = decode_stored(&stored, &never).unwrap();
            assert_eq!(
                (encode(&decoded).unwrap(), size),
                (bytes.clone(), bytes.len())
            );
            let (again, _) = encode_parts_framed(&request, frame, deflate).unwrap();
            assert_eq!(assemble_compressed(again), stored);
        }
    }

    /// A group's `valid` flag is never decoded but recomputed: a tampered
    /// destination escaping the tree fails the scheduler's validation of
    /// its holder instead of passing the "groups apart" shortcut that
    /// trusts the flag.
    #[test]
    fn a_tampered_escaping_group_destination_fails_validation() {
        let tool = input_group("tool.runfiles", "a");
        let request = with_nodes(vec![holder(0, &[&tool])]);
        let mut bytes = encode(&request).unwrap();
        let decoded = decode(&bytes).unwrap();
        assert!(decoded.nodes[0].groups[0].valid);
        assert_eq!(crate::scheduler::validate_node(&decoded.nodes[0]), Ok(()));
        // `tool.runfiles/_main/tools/a` -> `tool.runfiles/../../tools/a`
        // (same length: the postcard framing stays intact).
        let groups = sections(&bytes).unwrap().groups;
        let start = groups.as_ptr() as usize - bytes.as_ptr() as usize;
        let needle = b"tool.runfiles/_main/tools/a";
        let at = start
            + groups
                .windows(needle.len())
                .position(|window| window == needle)
                .expect("the destination is in the GROUPS section");
        bytes[at + "tool.runfiles/".len()..at + "tool.runfiles/".len() + 5]
            .copy_from_slice(b"../..");
        let tampered = decode(&bytes).unwrap();
        let group = &tampered.nodes[0].groups[0];
        assert_eq!(
            group.inputs[1].1,
            PathBuf::from("tool.runfiles/../../tools/a")
        );
        assert!(!group.valid);
        let error = crate::scheduler::validate_node(&tampered.nodes[0]).unwrap_err();
        assert!(
            error.contains("unsafe mapped path 'tool.runfiles/../../tools/a'"),
            "{error}"
        );
    }

    /// A container with these sections (the framing of [`encode`]).
    fn container(sections: &[(u32, &[u8])]) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&FORMAT.to_le_bytes());
        bytes.extend_from_slice(&(sections.len() as u32).to_le_bytes());
        for (kind, body) in sections {
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&(body.len() as u64).to_le_bytes());
        }
        for (_, body) in sections {
            bytes.extend_from_slice(body);
        }
        bytes
    }

    /// The GROUPS table and the actions' indices are checked: exactly one
    /// GROUPS section, every index in range, no group twice in one action,
    /// no group held by no action.
    #[test]
    fn damaged_group_tables_are_refused() {
        let (tool, other) = (
            input_group("tool.runfiles", "a"),
            input_group("other.runfiles", "b"),
        );
        let meta = postcard::to_stdvec(&meta_of(&sample())).unwrap();
        let one = to_section(&table_of(&[&tool])).unwrap();
        let two = to_section(&table_of(&[&tool, &other])).unwrap();
        let node = holder(0, &[]);
        let nodes = |indices: &[u32]| to_section(&vec![(&node, indices)]).unwrap();
        let decoded = |sections: &[(u32, &[u8])]| decode(&container(sections));
        // The well-formed container decodes.
        let fine = decoded(&[
            (SECTION_META, &meta),
            (SECTION_GROUPS, &one),
            (SECTION_NODES, &nodes(&[0])),
        ])
        .unwrap();
        assert!(same_group(&fine.nodes[0].groups[0], &tool));
        for (sections, expected) in [
            (
                vec![(SECTION_META, &meta[..]), (SECTION_NODES, &nodes(&[])[..])],
                "missing GROUPS section",
            ),
            (
                vec![
                    (SECTION_META, &meta[..]),
                    (SECTION_GROUPS, &one[..]),
                    (SECTION_GROUPS, &one[..]),
                ],
                "unexpected section kind 3",
            ),
            (
                vec![
                    (SECTION_META, &meta[..]),
                    (SECTION_GROUPS, &one[..]),
                    (SECTION_NODES, &nodes(&[1])[..]),
                ],
                "holds shared input group 1 of 1",
            ),
            (
                vec![
                    (SECTION_META, &meta[..]),
                    (SECTION_GROUPS, &two[..]),
                    (SECTION_NODES, &nodes(&[1, 1])[..]),
                ],
                "holds shared input group 1 twice",
            ),
            (
                vec![
                    (SECTION_META, &meta[..]),
                    (SECTION_GROUPS, &two[..]),
                    (SECTION_NODES, &nodes(&[1])[..]),
                ],
                "group 0 of 2 is held by no action",
            ),
            (
                vec![
                    (SECTION_META, &meta[..]),
                    (SECTION_GROUPS, &one[..one.len() - 1]),
                    (SECTION_NODES, &nodes(&[0])[..]),
                ],
                "shared input groups: ",
            ),
        ] {
            let error = decoded(&sections).map(|_| ()).unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    /// The round trip's check sees a group whose content or holder order
    /// differs from the encoding's.
    #[test]
    fn the_round_trip_check_compares_the_group_table() {
        let (tool, other) = (
            input_group("tool.runfiles", "a"),
            input_group("other.runfiles", "b"),
        );
        let request = with_nodes(vec![holder(0, &[&tool, &other]), holder(1, &[&other])]);
        let bytes = encode(&request).unwrap();
        assert!(encodes_to(&request, &bytes).unwrap());
        let changed = with_nodes(vec![
            holder(0, &[&tool, &input_group("other.runfiles", "c")]),
            holder(1, &[&other]),
        ]);
        assert!(!encodes_to(&changed, &bytes).unwrap());
        let reordered = with_nodes(vec![holder(0, &[&other, &tool]), holder(1, &[&other])]);
        assert!(!encodes_to(&reordered, &bytes).unwrap());
        // Equal content in a separate Arc per holder is one group: the
        // encoding does not depend on which allocations a parallel analysis
        // happened to share.
        let copied = with_nodes(vec![
            holder(0, &[&tool, &other]),
            holder(1, &[&input_group("other.runfiles", "b")]),
        ]);
        assert!(encodes_to(&copied, &bytes).unwrap());
        assert_eq!(table(&encode(&copied).unwrap()).len(), 2);
    }

    #[test]
    fn only_compiled_in_blobs_embed() {
        let mut request = sample();
        static OTHER: &[u8] = b"not a compiled-in blob";
        request.nodes[0].action.embedded_inputs = vec![("x".into(), OTHER)];
        assert!(
            encode(&request)
                .unwrap_err()
                .to_string()
                .contains("compiled-in")
        );
    }

    /// P8: a `map_each` captured value shared by several descriptions (and
    /// an equal value allocated apart) is written once per section, decodes
    /// to one shared value, and re-encodes to the same bytes; nested shared
    /// values are numbered before the value holding them.
    #[test]
    fn shared_captured_values_are_written_once_per_section() {
        use crate::snapshot::mapper::{
            MapperRef, ParamKind, Portable, PortableDefData, PortableValue, SharedValue,
        };
        let codec = |ext: &str| {
            SharedValue::new(PortableValue::Struct(vec![
                ("ext".into(), PortableValue::Str(ext.into())),
                (
                    "levels".into(),
                    PortableValue::Shared(SharedValue::new(PortableValue::List(vec![
                        PortableValue::Int(1),
                        PortableValue::Label("".into(), "pkg".into(), "t".into()),
                    ]))),
                ),
            ]))
        };
        let plan = |codec: SharedValue| {
            PortableValue::Shared(SharedValue::new(PortableValue::Instance {
                identity: "//pkg:defs.bzl%PlanInfo".into(),
                name: "PlanInfo".into(),
                fields: vec![
                    ("codec".into(), PortableValue::Shared(codec)),
                    (
                        "groups".into(),
                        PortableValue::Shared(SharedValue::new(PortableValue::Set(vec![
                            PortableValue::Str("unique-group-name".into()),
                        ]))),
                    ),
                ],
            }))
        };
        let shared = plan(codec(".tar.unique-ext"));
        let reference = |name: &str, captured: PortableValue| MapperRef {
            module: "//pkg:defs.bzl".into(),
            function: Portable::Def(PortableDefData {
                name: name.into(),
                begin: 1,
                end: 2,
                function_name: name.into(),
                params: vec![("f".into(), ParamKind::Required)],
                num_positional_only: 0,
                num_positional: 1,
                args: None,
                kwargs: None,
                captured: vec![Some(captured)],
            }),
        };
        let references = vec![
            reference("a", shared.clone()),
            reference("b", shared.clone()),
            // Equal contents, allocated apart.
            reference("c", plan(codec(".tar.unique-ext"))),
            reference("d", plan(codec(".other-ext"))),
        ];
        let bytes = to_section(&references).unwrap();
        let count = |needle: &[u8]| {
            bytes
                .windows(needle.len())
                .filter(|window| *window == needle)
                .count()
        };
        assert_eq!(count(b".tar.unique-ext"), 1);
        assert_eq!(count(b"unique-group-name"), 1);
        // The shared instance once, the one with another codec once more.
        assert_eq!(count(b"%PlanInfo"), 2);
        let decoded: Vec<MapperRef> = from_section(&bytes).unwrap();
        assert_eq!(decoded, references);
        assert_eq!(to_section(&decoded).unwrap(), bytes);
        let captured = |index: usize| match &decoded[index].function {
            Portable::Def(def) => match def.captured[0].as_ref().unwrap() {
                PortableValue::Shared(shared) => Arc::clone(shared.value()),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        };
        assert!(Arc::ptr_eq(&captured(0), &captured(1)) && Arc::ptr_eq(&captured(0), &captured(2)));
        assert!(!Arc::ptr_eq(&captured(0), &captured(3)));
        // Outside a section every value is written whole and decodes equal.
        let whole = postcard::to_stdvec(&references).unwrap();
        assert_eq!(
            postcard::from_bytes::<Vec<MapperRef>>(&whole).unwrap(),
            references
        );
    }
}
