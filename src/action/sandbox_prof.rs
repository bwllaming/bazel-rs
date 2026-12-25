//! P12 profile of input staging into per-action execution roots
//! (`PERF-STAGE sandbox-parts`, and `PERF-STAGE spawn` for each large
//! staging, under `BAZEL_RS_TIMING`; docs/HARDLINK_STAGING.md
//! "Staging at scale (P12)"): where the time of a sandboxed spawn's staging,
//! reconciliation, check and removal goes (microseconds) and how often.
//! Cheap: two relaxed atomic additions and a thread-local addition per
//! measured part.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

pub(in crate::action) const NAMES: [&str; 29] = [
    "ensure_kept",
    "ensure_new",
    "blob_hash",
    "blob_create",
    "blob_stripe",
    "copy_create",
    "copy_stripe",
    "copy_used",
    "link",
    "inspect",
    "mkdir",
    "distinct",
    "materialize",
    "kept_lookup",
    "tree_symlink",
    "live",
    "check_files",
    "check_blobs_removed",
    "remove_fresh",
    "reconcile_walk",
    "outputs_prepare",
    "rec_list",
    "rec_substat",
    "rec_verify",
    "rec_unlink",
    "rec_rmdir",
    "rec_entries",
    "take",
    "seal",
];
pub(in crate::action) const ENSURE_KEPT: usize = 0;
pub(in crate::action) const ENSURE_NEW: usize = 1;
pub(in crate::action) const BLOB_HASH: usize = 2;
pub(in crate::action) const BLOB_CREATE: usize = 3;
pub(in crate::action) const BLOB_STRIPE: usize = 4;
pub(in crate::action) const COPY_CREATE: usize = 5;
pub(in crate::action) const COPY_STRIPE: usize = 6;
pub(in crate::action) const COPY_USED: usize = 7;
pub(in crate::action) const LINK: usize = 8;
pub(in crate::action) const INSPECT: usize = 9;
pub(in crate::action) const MKDIR: usize = 10;
pub(in crate::action) const DISTINCT: usize = 11;
pub(in crate::action) const MATERIALIZE: usize = 12;
pub(in crate::action) const KEPT_LOOKUP: usize = 13;
pub(in crate::action) const TREE_SYMLINK: usize = 14;
pub(in crate::action) const LIVE: usize = 15;
pub(in crate::action) const CHECK_FILES: usize = 16;
pub(in crate::action) const CHECK_BLOBS_REMOVED: usize = 17;
pub(in crate::action) const REMOVE_FRESH: usize = 18;
pub(in crate::action) const RECONCILE_WALK: usize = 19;
pub(in crate::action) const OUTPUTS_PREPARE: usize = 20;
pub(in crate::action) const REC_LIST: usize = 21;
pub(in crate::action) const REC_SUBSTAT: usize = 22;
pub(in crate::action) const REC_VERIFY: usize = 23;
pub(in crate::action) const REC_UNLINK: usize = 24;
pub(in crate::action) const REC_RMDIR: usize = 25;
pub(in crate::action) const REC_ENTRIES: usize = 26;
pub(in crate::action) const TAKE: usize = 27;
pub(in crate::action) const SEAL: usize = 28;

pub(in crate::action) static MICROS: [AtomicU64; NAMES.len()] =
    [const { AtomicU64::new(0) }; NAMES.len()];
pub(in crate::action) static CALLS: [AtomicU64; NAMES.len()] =
    [const { AtomicU64::new(0) }; NAMES.len()];

thread_local! {
    /// This thread's microseconds per part since [`spawn_reset`] (the
    /// `PERF-STAGE spawn` line of one large staging).
    static SPAWN: RefCell<[u64; NAMES.len()]> = const { RefCell::new([0; NAMES.len()]) };
}

fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::diagnostic_switch(std::env::var_os("BAZEL_RS_TIMING")))
}

/// Adds the time since `since` to `slot` and counts a call.
pub(in crate::action) fn add(slot: usize, since: std::time::Instant) {
    add_micros(
        slot,
        u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX),
        1,
    );
}

/// Adds `micros` and `calls` to `slot`.
pub(in crate::action) fn add_micros(slot: usize, micros: u64, calls: u64) {
    if !enabled() {
        return;
    }
    MICROS[slot].fetch_add(micros, Ordering::Relaxed);
    CALLS[slot].fetch_add(calls, Ordering::Relaxed);
    SPAWN.with(|spawn| spawn.borrow_mut()[slot] += micros);
}

/// Counts `calls` of `slot` without time.
pub(in crate::action) fn count(slot: usize, calls: u64) {
    if enabled() {
        CALLS[slot].fetch_add(calls, Ordering::Relaxed);
    }
}

/// A thread's per-spawn parts ([`take_spawn`]).
pub(in crate::action) type Parts = [u64; NAMES.len()];

/// This thread's parts since [`spawn_reset`], taken.
pub(in crate::action) fn take_spawn() -> Parts {
    SPAWN.with(|spawn| std::mem::take(&mut *spawn.borrow_mut()))
}

/// Adds `parts` (another thread's, [`take_spawn`]) to this thread's.
pub(in crate::action) fn merge_spawn(parts: Parts) {
    SPAWN.with(|spawn| {
        for (sum, part) in spawn.borrow_mut().iter_mut().zip(parts) {
            *sum += part;
        }
    });
}

/// Starts this thread's per-spawn accounting.
pub(in crate::action) fn spawn_reset() {
    if enabled() {
        SPAWN.with(|spawn| *spawn.borrow_mut() = [0; NAMES.len()]);
    }
}

/// The `PERF-STAGE sandbox-parts` line.
pub(in crate::action) fn report() -> String {
    let mut line = String::from("PERF-STAGE sandbox-parts");
    for (index, name) in NAMES.iter().enumerate() {
        let calls = CALLS[index].load(Ordering::Relaxed);
        if calls > 0 {
            line.push_str(&format!(
                " {name}={:.3}s/{calls}",
                MICROS[index].load(Ordering::Relaxed) as f64 / 1e6
            ));
        }
    }
    line
}

/// The `PERF-STAGE spawn` line of a large staging: `head` (what the caller
/// knows: the action, its counts and phase times), then this thread's parts
/// since [`spawn_reset`].
pub(in crate::action) fn spawn_line(head: std::fmt::Arguments<'_>) {
    if !enabled() {
        return;
    }
    let mut line = format!("PERF-STAGE spawn {head} |");
    SPAWN.with(|spawn| {
        for (index, micros) in spawn.borrow().iter().enumerate() {
            if *micros > 0 {
                line.push_str(&format!(" {}={:.3}", NAMES[index], *micros as f64 / 1e6));
            }
        }
    });
    crate::snapshot::diag::line_fmt(format_args!("{line}"));
}
