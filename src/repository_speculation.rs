//! Parallel repository fetching (docs/PARALLEL_ANALYSIS.md, "Parallel
//! repository fetching"): while the coordinator analyzes, a small pool of
//! background workers executes the repository rules that phase-1 prefetch
//! (crate::prefetch) found the build is about to demand — the repositories
//! its load units were blocked on — so their downloads, extractions and
//! `execute()` calls overlap instead of running one after another at each
//! sequential demand.
//!
//! This module is the scheduling layer only: who executes which repository
//! when. A speculation runs the very materialization the coordinator would
//! run (crate::repository, through crate::repository_store), on a worker in
//! no-demand + reuse-only mode — a demand of anything not yet available (an
//! unprepared extension group, a repository nobody fetched, a local rule)
//! aborts it with the no-demand sentinel, and it is retried once the
//! coordinator satisfied that demand — with everything it would show held
//! back:
//! - what the rule prints (print(), the `execute(quiet=False)` echo, the
//!   reproducibility DEBUG lines, download retry warnings) is deferred into
//!   the speculation's buffer ([`defer_stderr`]);
//! - what it observes for the analysis snapshot is captured in a detached
//!   frame (crate::observed_fs::capture_detached), and the roots it obtained
//!   are recorded (crate::repository's `UnitRoots`).
//!
//! A successful speculation that printed nothing is published into the
//! repository's demand slot like a warm-reuse probe's value: its
//! observations and obtained roots count where the root begins to count for
//! the sequential engine (`DirectRuntime::mark_sequential`). One that printed
//! stays hidden from every probe until the coordinator demands the
//! repository ([`Speculations::take`]): the coordinator then replays its
//! observations, counts its roots and writes its output exactly where the
//! sequential engine would have executed the rule. A failed speculation is
//! dropped: the coordinator executes the rule itself at its demand, so its
//! errors and prints are the sequential ones.
//!
//! The pool lives as long as the phase-1 prefetcher; stopping it cancels the
//! speculations in flight (downloads and `execute()` subprocesses check
//! [`cancelled`]) and drops the queued ones.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// At most this many repositories execute speculatively at once (also at
/// most `--loading_phase_threads`, the prefetcher's width). Genuine Bazel
/// fetches as many repositories at once as Skyframe evaluates (up to
/// `--loading_phase_threads`) and bounds only their HTTP transfers, by
/// `--http_max_parallel_downloads` (default 8): the transfers share
/// crate::extension_download's permits, while extraction and `execute()`
/// (a wheel's installer, `go mod download`) run beside them.
pub(crate) const MAX_WORKERS: usize = 32;

/// The worker stack size (as the loading workers': Starlark evaluation).
const WORKER_STACK: usize = 16 << 20;

/// At most this many workers per worker of the width park in a dependency
/// wait at once ([`Speculations::parked`]): a parked worker is a thread
/// sleeping on a condition variable; hundreds of `go_repository` rules wait
/// for `bazel_gazelle_go_repository_tools` on ~/code.
const PARK_FACTOR: usize = 8;

/// How often one repository is attempted (a blocked attempt is retried once
/// its blocking demand is satisfied).
const MAX_ATTEMPTS: u32 = 4;

/// How long stopping the pool waits for cancelled speculations.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The error of a cancelled speculation (never shown: a speculation's
/// errors are dropped).
pub(crate) const CANCELLED: &str = "speculative repository fetch cancelled";

thread_local! {
    /// The speculation running on this thread.
    static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
}

struct Current {
    cancel: Arc<AtomicBool>,
    /// Set once the coordinator waits for this speculation: its transfers
    /// are demanded now ([`speculative`]).
    demanded: Arc<AtomicBool>,
    output: Vec<u8>,
    /// The pool whose worker runs it ([`Speculations::parked`]).
    pool: *const Shared,
}

/// Whether this thread executes a speculation.
pub(crate) fn active() -> bool {
    CURRENT.with(|current| current.borrow().is_some())
}

/// Whether the speculation running on this thread was cancelled (the pool
/// stopped): long-running work (a download, an `execute()` subprocess)
/// gives up.
pub(crate) fn cancelled() -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|current| current.cancel.load(Ordering::Relaxed))
    }) || ADOPTED.with(|adopted| {
        adopted
            .borrow()
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
    })
}

thread_local! {
    /// The cancellation of a speculation this thread works for without
    /// executing it: a non-blocking download's transfer
    /// (crate::repository_ctx's pending downloads).
    static ADOPTED: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Whether this thread works for a speculation (executes one, or transfers
/// one's non-blocking download): its downloads were not demanded yet
/// (crate::extension_download's permits let demanded transfers first).
pub(crate) fn speculative() -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|current| !current.demanded.load(Ordering::Relaxed))
    }) || (ADOPTED.with(|adopted| adopted.borrow().is_some())
        && !crate::extension_speculation::demanded())
        || crate::module_root_warm::active()
}

/// Whether the coordinator waits for the speculation running on this
/// thread (it demanded the repository): a dependency wait of the
/// speculation ends then (crate::repository).
pub(crate) fn demanded_now() -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|current| current.demanded.load(Ordering::Relaxed))
    })
}

/// The cancellation of the speculation running on this thread, if any.
pub(crate) fn cancel_token() -> Option<Arc<AtomicBool>> {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .map(|current| current.cancel.clone())
    })
}

/// Run `work` on this thread honouring `cancel` ([`cancelled`]).
pub(crate) fn with_cancel<R>(cancel: Option<Arc<AtomicBool>>, work: impl FnOnce() -> R) -> R {
    let previous = ADOPTED.with(|adopted| adopted.replace(cancel));
    let result = work();
    ADOPTED.with(|adopted| adopted.replace(previous));
    result
}

/// Bytes a repository rule writes to stderr as it executes: kept in the
/// running speculation's buffer (true), or for the caller to write live
/// (false, not a speculation thread).
pub(crate) fn defer_stderr(bytes: &[u8]) -> bool {
    CURRENT.with(|current| match current.borrow_mut().as_mut() {
        Some(current) => {
            current.output.extend_from_slice(bytes);
            true
        }
        None => false,
    })
}

/// Everything the speculation running on this thread deferred so far
/// (emptied).
pub(crate) fn take_output() -> Vec<u8> {
    CURRENT.with(|current| {
        current
            .borrow_mut()
            .as_mut()
            .map(|current| std::mem::take(&mut current.output))
            .unwrap_or_default()
    })
}

/// Withdraw the specification pointer(s) of `spec_key` in the repository
/// store `cache` — its own, and `workspace`'s
/// (crate::repository_store::workspace_pointer) — that name publication
/// `identity`: a speculation published it, but the invocation never
/// committed what the execution printed, so the next invocation must execute
/// the rule (and print) again instead of reusing it. The tree and manifest
/// stay (identical content may be claimed by other specifications).
/// Unrecorded and best-effort: a pointer another process rewrote in
/// between is left alone, or costs that process one re-execution — never a
/// wrong reuse (the warm probe revalidates whatever a pointer names).
pub(crate) fn withdraw_pointer(
    cache: &std::path::Path,
    canonical: &str,
    spec_key: &str,
    workspace: Option<&str>,
    identity: &str,
) {
    // Withdrawal changes selection too. Never race a publisher/adopter and
    // never wait while a dependent repository may hold another writer lock.
    let Ok(Some(_writer)) = crate::repository_slots::SlotWriter::try_acquire(cache, canonical)
    else {
        return;
    };
    #[derive(serde::Deserialize)]
    struct Pointer {
        identity: String,
    }
    let specs = cache.join("direct").join("specs");
    let pointers = std::iter::once(specs.join(spec_key)).chain(workspace.map(|workspace| {
        specs.join(crate::repository_store::workspace_pointer(
            spec_key, workspace,
        ))
    }));
    for pointer in pointers {
        // snapshot-unrecorded: undoes this process's own publication after
        // the outcome was dropped; nothing planned depends on the pointer.
        let names_it = std::fs::read(&pointer)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Pointer>(&bytes).ok())
            .is_some_and(|named| named.identity == identity);
        if names_it {
            let _ = std::fs::remove_file(&pointer);
        }
    }
}

/// What a successful speculation produced, for the coordinator's commit.
pub(crate) struct Outcome {
    pub root: PathBuf,
    /// Everything it wrote to stderr, in order.
    pub output: Vec<u8>,
    /// The roots it obtained and what it observed for the analysis snapshot.
    pub obtained: crate::repository_demand::Obtained,
    /// Undo the publication when the coordinator never commits this
    /// outcome ([`withdraw_pointer`]): the next
    /// invocation must print what this execution printed. Only an outcome
    /// that printed carries one (a silent one's pointer — perhaps one it
    /// merely reused, which a probe's publication of the slot may have
    /// used — stays).
    pub withdraw: Option<Box<dyn FnOnce() + Send>>,
    /// Its transfers' held download warnings (crate::download_warnings):
    /// its output holds them when committed; released when it never is.
    pub warnings: Option<crate::download_warnings::Held>,
}

impl Outcome {
    /// Never committed: its publication withdrawn (the next demand
    /// executes the rule and prints what it prints), its download
    /// warnings released for the next cache hit of their keys.
    pub(crate) fn discard(mut self) {
        if let Some(withdraw) = self.withdraw.take() {
            withdraw();
        }
        if let Some(warnings) = self.warnings.take() {
            warnings.release();
        }
    }
}

/// How a speculation ended (the job's result, see [`Speculations::start`]).
pub(crate) enum Finished {
    /// Published into the repository's demand slot (it printed nothing).
    Published,
    /// Kept for the coordinator's demand ([`Speculations::take`]).
    Done(Box<Outcome>),
    /// Aborted by the no-demand sentinel: retried once the demand it names
    /// is satisfied.
    Blocked(String),
    /// Failed, ineligible or nothing to do: the coordinator executes the
    /// rule itself, if it ever demands it.
    Failed,
}

/// Runs one speculation of a canonical repository name on a worker.
pub(crate) type Job = Arc<dyn Fn(&str) -> Finished + Send + Sync>;
/// Called (on a worker, no lock held) after a speculation published a root.
pub(crate) type Listener = Arc<dyn Fn() + Send + Sync>;

enum Entry {
    Queued {
        attempts: u32,
    },
    /// Its demanded flag ([`Current::demanded`]).
    Running(Arc<AtomicBool>),
    Done(Box<Outcome>),
    Published,
    Blocked {
        error: String,
        attempts: u32,
    },
    Failed,
    /// The coordinator demanded it: never speculated (again).
    Taken,
}

/// `PERF-DEPWAIT` telemetry (BAZEL_RS_TIMING=1): the dependency waits of
/// speculations (crate::repository), per kind: count, total wait, waits
/// that ran into their deadline, waits that ended with a root.
#[derive(Default)]
struct DependencyWaits {
    kinds: std::collections::BTreeMap<&'static str, (u64, u128, u64, u64)>,
    names: HashMap<String, (u64, u128)>,
}

static DEPENDENCY_WAITS: Mutex<Option<DependencyWaits>> = Mutex::new(None);

/// Note one dependency wait of a speculation (diagnostics only).
pub(crate) fn note_dependency_wait(
    kind: &'static str,
    canonical: &str,
    waited: std::time::Duration,
    timed_out: bool,
    served: bool,
) {
    if !crate::plan_timings::enabled() {
        return;
    }
    let mut guard = lock(&DEPENDENCY_WAITS);
    let waits = guard.get_or_insert_with(DependencyWaits::default);
    let entry = waits.kinds.entry(kind).or_default();
    entry.0 += 1;
    entry.1 += waited.as_micros();
    entry.2 += u64::from(timed_out);
    entry.3 += u64::from(served);
    let name = waits.names.entry(canonical.to_owned()).or_default();
    name.0 += 1;
    name.1 += waited.as_micros();
}

fn print_dependency_waits() {
    let Some(waits) = lock(&DEPENDENCY_WAITS).take() else {
        return;
    };
    for (kind, (count, micros, timed_out, served)) in &waits.kinds {
        crate::snapshot::diag::line_fmt(format_args!(
            "PERF-DEPWAIT kind={kind} count={count} wait={:.3}s timed_out={timed_out} served={served}",
            *micros as f64 / 1e6
        ));
    }
    let mut names: Vec<_> = waits.names.into_iter().collect();
    names.sort_by_key(|(_, (_, micros))| std::cmp::Reverse(*micros));
    for (name, (count, micros)) in names.into_iter().take(15) {
        crate::snapshot::diag::line_fmt(format_args!(
            "PERF-DEPWAIT name={name} count={count} wait={:.3}s",
            micros as f64 / 1e6
        ));
    }
}

/// `PERF-FETCH` telemetry (BAZEL_RS_TIMING=1).
#[derive(Default)]
struct Counts {
    requested: u64,
    started: u64,
    published: u64,
    done: u64,
    blocked: u64,
    failed: u64,
    retried: u64,
    /// Outcomes the coordinator committed, and how often it waited for a
    /// running speculation (with the total wait).
    taken: u64,
    waited: u64,
    wait_micros: u128,
    /// Demands of queued speculations nobody had started.
    missed: u64,
    /// Outcomes nobody committed, withdrawn when the pool stopped.
    withdrawn: u64,
}

#[derive(Default)]
struct State {
    /// The worker bound; 0 while the pool is stopped.
    width: usize,
    queue: VecDeque<String>,
    entries: HashMap<String, Entry>,
    running: usize,
    /// Workers whose speculation waits for a dependency
    /// ([`Speculations::parked`]): not counted in `running`, each lets one
    /// more worker run (at most `PARK_FACTOR * width` more).
    parked: usize,
    next: u64,
    cancel: Arc<AtomicBool>,
    job: Option<Job>,
    listener: Option<Listener>,
    jitter_millis: u64,
    counts: Counts,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Signalled when a speculation finishes, the queue gains work, or the
    /// pool stops.
    changed: Condvar,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Includes finalization/listeners, even after stop drops a handle at its
    /// bounded grace deadline. One increment/decrement per worker thread.
    live_workers: std::sync::atomic::AtomicUsize,
}

/// One repository set's speculations (crate::repository).
#[derive(Default)]
pub(crate) struct Speculations {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Speculations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Speculations")
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Speculations {
    pub(crate) fn quiescent(&self) -> bool {
        let Ok(state) = self.shared.state.try_lock() else {
            return false;
        };
        state.width == 0
            && state.running == 0
            && state.queue.is_empty()
            && self.shared.live_workers.load(Ordering::Acquire) == 0
    }
    /// Start accepting requests: at most `width` workers run `job`.
    pub(crate) fn start(&self, width: usize, job: Job, listener: Listener, jitter_millis: u64) {
        let mut state = lock(&self.shared.state);
        state.width = width.min(MAX_WORKERS);
        state.cancel = Arc::new(AtomicBool::new(false));
        state.job = Some(job);
        state.listener = Some(listener);
        state.jitter_millis = jitter_millis;
    }

    /// Whether the pool runs (requests are accepted).
    pub(crate) fn accepting(&self) -> bool {
        lock(&self.shared.state).width > 0
    }

    /// Queue `canonical`, unless the pool is stopped or it was requested
    /// (or demanded) before.
    pub(crate) fn request(&self, canonical: &str) {
        {
            let mut state = lock(&self.shared.state);
            if state.width == 0 || state.entries.contains_key(canonical) {
                return;
            }
            state.counts.requested += 1;
            state
                .entries
                .insert(canonical.to_owned(), Entry::Queued { attempts: 0 });
            state.queue.push_back(canonical.to_owned());
        }
        self.grow();
        self.shared.changed.notify_all();
    }

    /// Queue `canonical` again unless it is queued, running, finished
    /// with an outcome, published or taken (the evaluator's pool asks for
    /// a local rule once more: crate::repository's `wait_eval_local`).
    pub(crate) fn request_again(&self, canonical: &str) {
        {
            let mut state = lock(&self.shared.state);
            if state.width == 0 {
                return;
            }
            match state.entries.get(canonical) {
                None | Some(Entry::Failed) => {}
                Some(Entry::Blocked { attempts, .. }) if *attempts < MAX_ATTEMPTS => {}
                Some(_) => return,
            }
            let attempts = match state.entries.get(canonical) {
                Some(Entry::Blocked { attempts, .. }) => *attempts,
                _ => 0,
            };
            state.counts.requested += 1;
            state
                .entries
                .insert(canonical.to_owned(), Entry::Queued { attempts });
            state.queue.push_back(canonical.to_owned());
        }
        self.grow();
        self.shared.changed.notify_all();
    }

    /// Queue the speculation of `canonical` again when it is blocked (with
    /// attempts left): a speculation waiting for it as a dependency asks,
    /// what blocked it may be there now (or it may now use a group's
    /// speculative preparation: crate::repository's `request_eval_local`).
    /// Whether it was queued.
    pub(crate) fn requeue_blocked(&self, canonical: &str) -> bool {
        {
            let mut state = lock(&self.shared.state);
            if state.width == 0 {
                return false;
            }
            let Some(Entry::Blocked { attempts, .. }) = state.entries.get(canonical) else {
                return false;
            };
            if *attempts >= MAX_ATTEMPTS {
                return false;
            }
            let attempts = *attempts;
            state.counts.retried += 1;
            state
                .entries
                .insert(canonical.to_owned(), Entry::Queued { attempts });
            state.queue.push_back(canonical.to_owned());
        }
        self.grow();
        self.shared.changed.notify_all();
        true
    }

    /// Whether the speculation of `canonical` is queued or runs (the
    /// evaluator's serving pool holds a lane blocker waiting for it until
    /// it is not: crate::engine::eval's `Bodies::lane_ready`).
    pub(crate) fn in_flight(&self, canonical: &str) -> bool {
        let state = lock(&self.shared.state);
        state.width > 0
            && matches!(
                state.entries.get(canonical),
                Some(Entry::Queued { .. } | Entry::Running(_))
            )
    }

    /// Whether the speculation of `canonical` may still publish its root
    /// into the demand slot: never requested, queued, running, or
    /// published. Not when it holds an outcome only the coordinator commits
    /// (it printed), failed, is blocked, or was taken.
    pub(crate) fn may_publish(&self, canonical: &str) -> bool {
        let state = lock(&self.shared.state);
        state.width > 0
            && matches!(
                state.entries.get(canonical),
                None | Some(Entry::Queued { .. } | Entry::Running(_) | Entry::Published)
            )
    }

    /// Wait (at most `timeout`) while the speculation of `canonical` is
    /// queued or runs; the sentinel it is blocked on, if it is.
    pub(crate) fn wait_settled(
        &self,
        canonical: &str,
        timeout: std::time::Duration,
    ) -> Option<String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = lock(&self.shared.state);
        while state.width > 0
            && matches!(
                state.entries.get(canonical),
                Some(Entry::Queued { .. } | Entry::Running(_))
            )
        {
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        match state.entries.get(canonical) {
            Some(Entry::Blocked { error, .. }) => Some(error.clone()),
            _ => None,
        }
    }

    /// Whether probes must not serve `canonical` (its speculation is
    /// executing, or holds an outcome only the coordinator may commit).
    pub(crate) fn hides(&self, canonical: &str) -> bool {
        matches!(
            lock(&self.shared.state).entries.get(canonical),
            Some(Entry::Running(_) | Entry::Done(_))
        )
    }

    /// Wait (at most `timeout`) while the speculation of `canonical` runs:
    /// a committed load demands it now (its transfers are demanded,
    /// [`speculative`]). Whether it finished; after a timeout its transfers
    /// are speculative again unless something else demanded them (the
    /// coordinator's [`Self::take`] marks them again whenever it wakes).
    pub(crate) fn wait_running(&self, canonical: &str, timeout: std::time::Duration) -> bool {
        let waited = std::time::Instant::now();
        let _waited = crate::eval_timeline::Interval("a repository speculation waited for", waited);
        let _blocked =
            crate::eval_timeline::blocked_on(|| format!("the repository speculation {canonical}"));
        let deadline = std::time::Instant::now() + timeout;
        let mut state = lock(&self.shared.state);
        let mut marked: Option<Arc<AtomicBool>> = None;
        while let Some(Entry::Running(demanded)) = state.entries.get(canonical) {
            if marked.is_none() && !demanded.swap(true, Ordering::Relaxed) {
                marked = Some(demanded.clone());
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                if let Some(demanded) = marked {
                    demanded.store(false, Ordering::Relaxed);
                    drop(state);
                    // A coordinator waiting in `take` marks it again.
                    self.shared.changed.notify_all();
                }
                return false;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    /// The coordinator demands `canonical`: the outcome of its speculation
    /// (waiting while it runs), or `None` when the coordinator executes the
    /// rule itself. Either way it is never speculated again.
    pub(crate) fn take(&self, canonical: &str) -> Option<Box<Outcome>> {
        let _blocked = crate::eval_timeline::blocked_on(|| {
            format!("taking the repository speculation {canonical}")
        });
        let mut state = lock(&self.shared.state);
        let mut waited = None;
        loop {
            match state.entries.get(canonical) {
                Some(Entry::Running(demanded)) => {
                    demanded.store(true, Ordering::Relaxed);
                    if waited.is_none() {
                        waited = Some(std::time::Instant::now());
                        state.counts.waited += 1;
                    }
                    state = self
                        .shared
                        .changed
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                Some(Entry::Done(_)) => {
                    if let Some(started) = waited {
                        state.counts.wait_micros += started.elapsed().as_micros();
                    }
                    state.counts.taken += 1;
                    let Some(Entry::Done(outcome)) =
                        state.entries.insert(canonical.to_owned(), Entry::Taken)
                    else {
                        unreachable!("matched above");
                    };
                    return Some(outcome);
                }
                entry => {
                    let queued = matches!(entry, Some(Entry::Queued { .. }));
                    if let Some(started) = waited {
                        state.counts.wait_micros += started.elapsed().as_micros();
                    }
                    if queued {
                        state.counts.missed += 1;
                    }
                    // A queued name stays in the queue; workers skip it.
                    state.entries.insert(canonical.to_owned(), Entry::Taken);
                    return None;
                }
            }
        }
    }

    /// Queue again every blocked speculation whose blocking demand `ready`
    /// reports satisfied.
    pub(crate) fn retry(&self, ready: &dyn Fn(&str) -> bool) {
        self.retry_named(&|_, error| ready(error));
    }

    /// [`Self::retry`] with the speculation's name: `ready(name, error)`.
    pub(crate) fn retry_named(&self, ready: &dyn Fn(&str, &str) -> bool) {
        let mut changed = false;
        {
            let mut state = lock(&self.shared.state);
            if state.width == 0 {
                return;
            }
            let ready_names: Vec<String> = state
                .entries
                .iter()
                .filter_map(|(name, entry)| match entry {
                    Entry::Blocked { error, attempts }
                        if *attempts < MAX_ATTEMPTS && ready(name, error) =>
                    {
                        Some(name.clone())
                    }
                    _ => None,
                })
                .collect();
            for name in ready_names {
                let Some(Entry::Blocked { attempts, .. }) = state.entries.remove(&name) else {
                    continue;
                };
                state.counts.retried += 1;
                state
                    .entries
                    .insert(name.clone(), Entry::Queued { attempts });
                state.queue.push_back(name);
                changed = true;
            }
        }
        if changed {
            self.grow();
            self.shared.changed.notify_all();
        }
    }

    /// Stop the pool: cancel the speculations in flight (and wait for
    /// them), drop the queued and blocked ones. Outcomes kept for the
    /// coordinator stay takeable.
    pub(crate) fn stop(&self) {
        {
            let mut state = lock(&self.shared.state);
            if state.width == 0 {
                return;
            }
            state.width = 0;
            state.cancel.store(true, Ordering::SeqCst);
            state.queue.clear();
        }
        self.shared.changed.notify_all();
        let handles = std::mem::take(&mut *lock(&self.shared.workers));
        let workers = handles.len();
        // Cancelled downloads stop at their next read and `execute()`
        // subprocesses are killed at once; a worker still blocked after the
        // grace period (a server that never answers) is left to finish on
        // its own — whatever it publishes stays unseen until a demand.
        let deadline = std::time::Instant::now() + STOP_GRACE;
        for handle in handles {
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        let mut state = lock(&self.shared.state);
        state.job = None;
        state.listener = None;
        // An outcome nobody committed during phase 1 is dropped (a later
        // demand executes the rule itself) and its publication withdrawn:
        // what it printed was never shown.
        let mut withdrawn = Vec::new();
        let mut released = Vec::new();
        state.entries.retain(|_, entry| match entry {
            Entry::Queued { .. } | Entry::Running(_) | Entry::Blocked { .. } => false,
            Entry::Done(outcome) => {
                withdrawn.extend(outcome.withdraw.take());
                released.extend(outcome.warnings.take());
                false
            }
            _ => true,
        });
        state.counts.withdrawn += withdrawn.len() as u64;
        if crate::plan_timings::enabled() {
            let counts = &state.counts;
            crate::snapshot::diag::line_fmt(format_args!(
                "PERF-FETCH workers={workers} requested={} started={} published={} done={} blocked={} failed={} retried={} taken={} waited={} wait={:.3}s missed={} withdrawn={}",
                counts.requested,
                counts.started,
                counts.published,
                counts.done,
                counts.blocked,
                counts.failed,
                counts.retried,
                counts.taken,
                counts.waited,
                counts.wait_micros as f64 / 1e6,
                counts.missed,
                counts.withdrawn,
            ));
        }
        state.counts = Counts::default();
        drop(state);
        print_dependency_waits();
        for withdraw in withdrawn {
            withdraw();
        }
        // Their warnings print at the next cache hit of their keys.
        for warnings in released {
            warnings.release();
        }
    }

    /// Run `wait` (a speculation's wait for a dependency it needs) with
    /// this thread's worker parked when it is one of this pool's: another
    /// worker runs queued speculations meanwhile — the dependency itself,
    /// if it is queued — so that waiting workers never hold the pool. At
    /// most `PARK_FACTOR * width` workers park at once; a worker of this
    /// pool that cannot park does not wait (`None`: its speculation blocks and is
    /// retried once the dependency is there, as before dependency waits).
    /// Other threads (a committed unit's probe, an extension evaluated
    /// ahead on its own pool) wait as they are.
    pub(crate) fn parked<R>(&self, wait: impl FnOnce() -> R) -> Option<R> {
        let pool = Arc::as_ptr(&self.shared);
        let ours = CURRENT.with(|current| {
            current
                .borrow()
                .as_ref()
                .is_some_and(|current| std::ptr::eq(current.pool, pool))
        });
        if ours {
            let mut state = lock(&self.shared.state);
            if !(state.width > 0 && state.running > 0 && state.parked < state.width * PARK_FACTOR) {
                return None;
            }
            state.running -= 1;
            state.parked += 1;
            drop(state);
            self.grow();
            self.shared.changed.notify_all();
        }
        let result = wait();
        if ours {
            // Back within the width: the job resumes once a worker's slot is
            // free (a dependency many waited for releases them all at once).
            let mut state = lock(&self.shared.state);
            while state.width > 0 && state.running >= state.width {
                state = self
                    .shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.parked -= 1;
            state.running += 1;
        }
        Some(result)
    }

    /// Move `canonical` to the front of the queue when it is queued: a
    /// speculation waits for it as a dependency.
    pub(crate) fn prioritize(&self, canonical: &str) {
        let mut state = lock(&self.shared.state);
        if !matches!(state.entries.get(canonical), Some(Entry::Queued { .. })) {
            return;
        }
        if let Some(position) = state.queue.iter().position(|name| name == canonical)
            && position > 0
            && let Some(name) = state.queue.remove(position)
        {
            state.queue.push_front(name);
        }
    }

    /// Start workers until every queued or running speculation has one (at
    /// most the width). A worker that cannot be spawned leaves its work to
    /// the coordinator.
    fn grow(&self) {
        // Lock order: the worker list, then the state.
        let mut workers = lock(&self.shared.workers);
        let wanted = {
            let state = lock(&self.shared.state);
            if state.width == 0 {
                return;
            }
            (state.queue.len() + state.running).min(state.width) + state.parked
        };
        while workers.len() < wanted {
            let index = workers.len() as u64;
            let shared = self.shared.clone();
            shared.live_workers.fetch_add(1, Ordering::AcqRel);
            let spawned = std::thread::Builder::new()
                .name("bazel-rs-fetch".to_owned())
                .stack_size(WORKER_STACK)
                .spawn(move || {
                    struct Live(Arc<Shared>);
                    impl Drop for Live {
                        fn drop(&mut self) {
                            self.0.live_workers.fetch_sub(1, Ordering::Release);
                        }
                    }
                    let live = Live(shared);
                    worker(&live.0, index);
                });
            match spawned {
                Ok(handle) => workers.push(handle),
                Err(_) => {
                    self.shared.live_workers.fetch_sub(1, Ordering::Release);
                    break;
                }
            }
        }
    }
}

fn worker(shared: &Arc<Shared>, index: u64) {
    loop {
        let demanded = Arc::new(AtomicBool::new(false));
        let (canonical, attempts, job, cancel, jitter, sequence) = {
            let mut state = lock(&shared.state);
            loop {
                if state.width == 0 {
                    return;
                }
                if state.running < state.width
                    && let Some(canonical) = state.queue.pop_front()
                {
                    let Some(Entry::Queued { attempts }) = state.entries.get(&canonical) else {
                        continue; // taken by the coordinator meanwhile
                    };
                    let attempts = *attempts + 1;
                    let Some(job) = state.job.clone() else {
                        return;
                    };
                    state
                        .entries
                        .insert(canonical.clone(), Entry::Running(demanded.clone()));
                    state.running += 1;
                    state.counts.started += 1;
                    state.next += 1;
                    break (
                        canonical,
                        attempts,
                        job,
                        state.cancel.clone(),
                        state.jitter_millis,
                        state.next,
                    );
                }
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        if jitter > 0 {
            // BAZEL_RS_LOADING_JITTER (hidden test hook): reproducible
            // delays reorder speculations; results must not change.
            let roll = crate::engine::loading_jitter_roll(sequence, index);
            std::thread::sleep(std::time::Duration::from_millis(roll % (jitter + 1)));
        }
        CURRENT.with(|current| {
            *current.borrow_mut() = Some(Current {
                cancel: cancel.clone(),
                demanded,
                output: Vec::new(),
                pool: Arc::as_ptr(shared),
            });
        });
        let finished = crate::internal_error::recoverable_asserted(|| job(&canonical))
            .unwrap_or(Finished::Failed);
        CURRENT.with(|current| *current.borrow_mut() = None);
        drop(job);
        let mut published = false;
        let listener = {
            let mut state = lock(&shared.state);
            state.running -= 1;
            // Once the pool stopped, an outcome is never committed (the
            // stop dropped the others): its publication is withdrawn.
            let entry = match finished {
                Finished::Blocked(_) if cancel.load(Ordering::SeqCst) => {
                    state.counts.failed += 1;
                    Entry::Failed
                }
                Finished::Done(outcome) if cancel.load(Ordering::SeqCst) => {
                    // (Counted only when something is withdrawn: a silent
                    // outcome keeps its publication.)
                    if outcome.withdraw.is_some() {
                        state.counts.withdrawn += 1;
                    }
                    // Withdraws its publication and releases its held
                    // download warnings, like the other drops.
                    outcome.discard();
                    Entry::Failed
                }
                Finished::Published => {
                    state.counts.published += 1;
                    published = true;
                    Entry::Published
                }
                Finished::Done(outcome) => {
                    state.counts.done += 1;
                    Entry::Done(outcome)
                }
                Finished::Blocked(error) => {
                    state.counts.blocked += 1;
                    Entry::Blocked { error, attempts }
                }
                Finished::Failed => {
                    state.counts.failed += 1;
                    Entry::Failed
                }
            };
            // The coordinator never takes a running entry away (it waits),
            // so the entry is still ours.
            state.entries.insert(canonical, entry);
            state.listener.clone()
        };
        shared.changed.notify_all();
        if published && let Some(listener) = listener {
            listener();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn outcome(root: &str, output: &[u8]) -> Box<Outcome> {
        Box::new(Outcome {
            root: PathBuf::from(root),
            output: output.to_vec(),
            obtained: crate::repository_demand::Obtained::default(),
            withdraw: None,
            warnings: None,
        })
    }

    #[test]
    fn phase_boundary_rejects_idle_pools_and_late_publication_listeners_without_waiting() {
        let speculations = Speculations::default();
        assert!(speculations.quiescent());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        speculations.start(
            1,
            Arc::new(|_| Finished::Published),
            Arc::new(move || {
                entered_tx.send(()).unwrap();
                lock(&release_rx)
                    .recv_timeout(Duration::from_secs(60))
                    .unwrap();
            }),
            0,
        );
        assert!(
            !speculations.quiescent(),
            "idle enabled pool can admit work"
        );
        speculations.request("late-listener");
        entered_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        // Ownership state after stop's bounded grace expires: running=0 and
        // no retained handle, but a listener still owns possible output/work.
        lock(&speculations.shared.state).width = 0;
        assert_eq!(lock(&speculations.shared.state).running, 0);
        let handles = std::mem::take(&mut *lock(&speculations.shared.workers));
        assert!(!speculations.quiescent());
        release_tx.send(()).unwrap();
        for handle in handles {
            handle.join().unwrap();
        }
        assert!(speculations.quiescent());
        let _guard = lock(&speculations.shared.state);
        assert!(!speculations.quiescent(), "a busy ownership lock is a miss");
    }

    /// A speculation's prints are deferred on its thread only; the
    /// coordinator takes a finished outcome, waits for a running one, and
    /// demands of a queued or unknown name are the coordinator's own (and
    /// never speculated afterwards).
    #[test]
    fn take_waits_for_running_and_claims_names() {
        let speculations = Speculations::default();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let (started_tx, started_rx) = mpsc::channel::<String>();
        let started_tx = Mutex::new(started_tx);
        let job: Job = Arc::new(move |name: &str| {
            assert!(active());
            assert!(defer_stderr(format!("{name} printed\n").as_bytes()));
            lock(&started_tx).send(name.to_owned()).unwrap();
            lock(&release_rx)
                .recv_timeout(Duration::from_secs(60))
                .unwrap();
            let output = take_output();
            match name {
                "quiet" => Finished::Published,
                "blocked" => Finished::Blocked("needs other".to_owned()),
                _ => Finished::Done(outcome(name, &output)),
            }
        });
        assert!(!active());
        assert!(!defer_stderr(b"live"));
        speculations.start(1, job, Arc::new(|| {}), 0);
        speculations.request("loud");
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(60)).unwrap(),
            "loud"
        );
        assert!(speculations.hides("loud"));
        // A second request of the same name is ignored.
        speculations.request("loud");
        speculations.request("quiet");
        std::thread::scope(|scope| {
            let taker = scope.spawn(|| speculations.take("loud"));
            std::thread::sleep(Duration::from_millis(50));
            release_tx.send(()).unwrap();
            let taken = taker.join().unwrap().expect("an outcome");
            assert_eq!(taken.root, PathBuf::from("loud"));
            assert_eq!(taken.output, b"loud printed\n");
        });
        assert!(!speculations.hides("loud"));
        assert!(speculations.take("loud").is_none(), "taken once");
        // "quiet" was queued behind "loud" (one worker): it runs now.
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(60)).unwrap(),
            "quiet"
        );
        release_tx.send(()).unwrap();
        // An unknown name is the coordinator's and never speculated.
        assert!(speculations.take("never").is_none());
        speculations.request("never");
        // Blocked speculations retry once ready.
        speculations.request("blocked");
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(60)).unwrap(),
            "blocked"
        );
        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !matches!(
            lock(&speculations.shared.state).entries.get("blocked"),
            Some(Entry::Blocked { .. })
        ) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        speculations.retry(&|error| error == "needs other");
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(60)).unwrap(),
            "blocked"
        );
        release_tx.send(()).unwrap();
        speculations.stop();
        assert!(started_rx.try_recv().is_err(), "'never' was not speculated");
        let state = lock(&speculations.shared.state);
        assert!(matches!(state.entries.get("quiet"), Some(Entry::Published)));
        assert!(
            matches!(state.entries.get("blocked"), None | Some(Entry::Failed)),
            "never retried after the stop"
        );
    }

    /// A committed load's probe waits for the running speculation of the
    /// repository it demands (marking it demanded), never past its bound,
    /// and not at all for one not running.
    #[test]
    fn wait_running_waits_for_the_speculation_in_flight() {
        let speculations = Speculations::default();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let started_tx = Mutex::new(started_tx);
        let job: Job = Arc::new(move |_: &str| {
            lock(&started_tx).send(()).unwrap();
            lock(&release_rx)
                .recv_timeout(Duration::from_secs(60))
                .unwrap();
            assert!(!speculative(), "demanded by the waiting probe");
            Finished::Published
        });
        speculations.start(1, job, Arc::new(|| {}), 0);
        // Nothing runs: no wait.
        let started = std::time::Instant::now();
        assert!(speculations.wait_running("idle", Duration::from_secs(60)));
        assert!(started.elapsed() < Duration::from_secs(30));
        speculations.request("r");
        started_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        // Bounded: after the timeout its transfers are speculative again.
        assert!(!speculations.wait_running("r", Duration::from_millis(20)));
        assert!(speculations.hides("r"));
        let Some(Entry::Running(demanded)) =
            lock(&speculations.shared.state)
                .entries
                .get("r")
                .map(|entry| match entry {
                    Entry::Running(demanded) => Entry::Running(demanded.clone()),
                    _ => Entry::Failed,
                })
        else {
            panic!("running");
        };
        assert!(
            !demanded.load(Ordering::Relaxed),
            "not demanded after the timeout"
        );
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| speculations.wait_running("r", Duration::from_secs(60)));
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                demanded.load(Ordering::Relaxed),
                "demanded while waited for"
            );
            release_tx.send(()).unwrap();
            assert!(waiter.join().unwrap());
        });
        assert!(!speculations.hides("r"));
        speculations.stop();
    }

    /// A speculation waiting for a queued dependency parks its worker: on a
    /// one-worker pool the dependency (moved to the queue's front) runs
    /// meanwhile, before what was queued earlier, and the waiter sees it
    /// settled long before its deadline; the pool's width holds again after.
    #[test]
    fn a_parked_wait_lets_its_queued_dependency_run_first() {
        let speculations = Speculations::default();
        let pool = Speculations {
            shared: speculations.shared.clone(),
        };
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let (done_tx, done_rx) = mpsc::channel::<Duration>();
        let done_tx = Mutex::new(done_tx);
        let job: Job = {
            let order = order.clone();
            Arc::new(move |name: &str| {
                lock(&order).push(name.to_owned());
                if name == "a" {
                    pool.request("dep");
                    pool.prioritize("dep");
                    let started = std::time::Instant::now();
                    let settled = pool.parked(|| {
                        // A parked worker (not running) cannot park again: it does not wait.
                        assert_eq!(pool.parked(|| ()), None);
                        let _ = pool.wait_settled("dep", Duration::from_secs(60));
                        !pool.in_flight("dep")
                    });
                    assert_eq!(settled, Some(true), "parked: the dependency ran meanwhile");
                    let settled = true;
                    assert!(settled, "the dependency ran while its waiter was parked");
                    lock(&done_tx).send(started.elapsed()).unwrap();
                    let state = lock(&pool.shared.state);
                    assert_eq!((state.parked, state.running), (0, 1));
                }
                Finished::Published
            })
        };
        speculations.start(1, job, Arc::new(|| {}), 0);
        speculations.request("a");
        speculations.request("x");
        speculations.request("y");
        let waited = done_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(waited < Duration::from_secs(30));
        for name in ["x", "y"] {
            assert!(
                speculations
                    .wait_settled(name, Duration::from_secs(60))
                    .is_none()
            );
        }
        assert_eq!(&lock(&order)[..2], ["a", "dep"]);
        speculations.stop();
    }

    /// Stopping the pool cancels the speculation in flight (it sees
    /// [`cancelled`]) and drops what is queued.
    #[test]
    fn stop_cancels_running_and_drops_queued() {
        let speculations = Speculations::default();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let started_tx = Mutex::new(started_tx);
        let job: Job = Arc::new(move |_: &str| {
            lock(&started_tx).send(()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while !cancelled() {
                assert!(std::time::Instant::now() < deadline, "never cancelled");
                std::thread::sleep(Duration::from_millis(1));
            }
            // A cancelled download or subprocess fails the job.
            Finished::Failed
        });
        speculations.start(1, job, Arc::new(|| {}), 0);
        speculations.request("a");
        speculations.request("b");
        started_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        speculations.stop();
        assert!(started_rx.try_recv().is_err(), "b never started");
        assert!(
            speculations.take("a").is_none(),
            "a cancelled: the coordinator's"
        );
        assert!(speculations.take("b").is_none());
    }
}
