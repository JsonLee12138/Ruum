//! N-way per-host scan coordinators providing a 60s snapshot cache and
//! single-flight coalescing across `Local` and individual `Ssh(profile_id)`
//! streams without blocking or mixing hosts.
//!
//! Concurrency invariants:
//! * **Zero nested mutexes**: `inner` and `flight.state` are never held
//!   simultaneously. `active_waiters` is an `AtomicUsize` updated before
//!   releasing `inner` so waiter deregistration cannot race with new joins.
//! * **Generation guard**: `invalidate_all()` clears the cache and increments
//!   `generation`; completions only populate the cache when the flight is still
//!   the active entry in `inflight` AND its generation matches `inner.generation`.
//! * **Write-once outcome**: `flight.state` is written only when `None`, so a
//!   cancelled stale worker can never overwrite `FlightOutcome::Superseded`.
//! * **Never cancel running scans on normal callers**: normal entries
//!   (`join_or_begin_external`, `get_or_scan_with`, `get_or_scan_with_ancestor`)
//!   always reuse fresh snapshots or wait on an existing in-flight scan; only
//!   explicit forced refreshes (`begin_external_flight` /
//!   `replace_external_flight`) cancel an obsolete worker and forward waiters.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rustc_hash::FxHashMap;

use crate::remote::Snapshot;
use crate::removal::normalize;
use crate::tree::Node;

/// Freshness TTL for reusing scanned directory snapshots before triggering a
/// new filesystem or SSH traversal.
pub const SCAN_CACHE_TTL: Duration = Duration::from_mins(1);

/// Cooperative cancellation sentinel returned when a caller cancels waiting.
///
/// Kept identical to `ai_cli::AI_CANCELLED_SENTINEL` so downstream
/// `is_ai_cancelled_error` checks recognize cancelled coordinator waits even
/// when `ruum-core` is compiled with `--no-default-features`.
pub const SCAN_CANCELLED_SENTINEL: &str = "__ruum_ai_cancelled__";

/// Error string emitted when an externally owned flight is dropped unfinished.
pub const EXTERNAL_SCAN_CANCELLED: &str = "external scan cancelled";

const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(40);
const MAX_SUPERSEDED_HOPS: usize = 16;

/// Distinct scan & AI execution stream key per host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum HostStreamId {
    Local,
    Ssh(String),
}

#[derive(Clone, Debug)]
struct CacheEntry<T> {
    value: T,
    captured_at: Instant,
}

#[derive(Clone, Debug)]
enum FlightOutcome<T> {
    Done(Result<T, String>),
    Superseded(Arc<InFlightScan<T>>),
}

#[derive(Debug)]
struct InFlightScan<T> {
    generation: u64,
    owned_by_external: bool,
    active_waiters: AtomicUsize,
    worker_cancel: Arc<AtomicBool>,
    state: Mutex<Option<FlightOutcome<T>>>,
    cv: Condvar,
}

impl<T> InFlightScan<T> {
    fn new(
        owned_by_external: bool,
        generation: u64,
        initial_waiters: usize,
    ) -> Self {
        Self {
            generation,
            owned_by_external,
            active_waiters: AtomicUsize::new(initial_waiters),
            worker_cancel: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(None),
            cv: Condvar::new(),
        }
    }
}

/// Core 60s cache + symmetric single-flight coalescer parameterized by key `K`
/// and cached value `V`.
#[derive(Debug)]
struct ScanCoordinatorInner<K, V> {
    generation: u64,
    cache: FxHashMap<K, CacheEntry<V>>,
    inflight: FxHashMap<K, Arc<InFlightScan<V>>>,
}

impl<K, V> Default for ScanCoordinatorInner<K, V> {
    fn default() -> Self {
        Self {
            generation: 0,
            cache: FxHashMap::default(),
            inflight: FxHashMap::default(),
        }
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn resolve_flight<K, V>(
    inner_arc: &Mutex<ScanCoordinatorInner<K, V>>,
    key: &K,
    flight: &Arc<InFlightScan<V>>,
    outcome: Result<V, String>,
) where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    {
        let mut inner = lock_unpoison(inner_arc);
        let was_current_inflight = inner
            .inflight
            .get(key)
            .is_some_and(|cur| Arc::ptr_eq(cur, flight));
        if was_current_inflight {
            inner.inflight.remove(key);
        }
        if was_current_inflight
            && flight.generation == inner.generation
            && let Ok(ref val) = outcome
        {
            inner.cache.insert(
                key.clone(),
                CacheEntry {
                    value: val.clone(),
                    captured_at: Instant::now(),
                },
            );
        }
    }
    let should_notify = {
        let mut st = lock_unpoison(&flight.state);
        if st.is_none() {
            *st = Some(FlightOutcome::Done(outcome));
            true
        } else {
            false
        }
    };
    if should_notify {
        flight.cv.notify_all();
    }
}

fn release_waiter<K, V>(
    inner_arc: &Mutex<ScanCoordinatorInner<K, V>>,
    key: &K,
    flight: &Arc<InFlightScan<V>>,
) where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    let prev = flight.active_waiters.fetch_sub(1, Ordering::AcqRel);
    if prev != 1 || flight.owned_by_external {
        return;
    }
    let removed = {
        let mut inner = lock_unpoison(inner_arc);
        if flight.active_waiters.load(Ordering::Acquire) == 0
            && inner
                .inflight
                .get(key)
                .is_some_and(|cur| Arc::ptr_eq(cur, flight))
        {
            inner.inflight.remove(key);
            true
        } else {
            false
        }
    };
    if removed {
        let still_running = flight.state.lock().is_ok_and(|g| g.is_none());
        if still_running {
            flight.worker_cancel.store(true, Ordering::Release);
        }
    }
}

/// Completes or aborts an externally driven scan (such as an Explore UI walk)
/// so coalesced callers wait on it instead of spawning a second traversal.
#[derive(Debug)]
pub struct ExternalFlightHandle<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    inner: Arc<Mutex<ScanCoordinatorInner<K, V>>>,
    key: K,
    flight: Arc<InFlightScan<V>>,
    finished: bool,
}

impl<K, V> ExternalFlightHandle<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// The primary cache key owned by this external flight.
    pub const fn key(&self) -> &K {
        &self.key
    }

    /// Cache `value` under an additional alias key (for example, caching both
    /// `"~"` and the resolved remote `header.root`) only when this flight is
    /// still active and matches the current coordinator generation.
    pub fn seed_alias_if_current(&self, alias: K, value: V) -> bool {
        if self.finished {
            return false;
        }
        let mut inner = lock_unpoison(&self.inner);
        let is_current = inner
            .inflight
            .get(&self.key)
            .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight));
        if is_current && self.flight.generation == inner.generation {
            inner.cache.insert(
                alias,
                CacheEntry {
                    value,
                    captured_at: Instant::now(),
                },
            );
            true
        } else {
            false
        }
    }

    /// Resolve this external flight and wake all joined waiters.
    pub fn finish(mut self, outcome: Result<V, String>) {
        resolve_flight(&self.inner, &self.key, &self.flight, outcome);
        self.finished = true;
    }
}

impl<K, V> Drop for ExternalFlightHandle<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        if !self.finished {
            resolve_flight(
                &self.inner,
                &self.key,
                &self.flight,
                Err(EXTERNAL_SCAN_CANCELLED.to_owned()),
            );
            self.finished = true;
        }
    }
}

/// Non-blocking handle held by an external caller (such as a GUI window tick)
/// waiting on an already-running scan without cancelling it.
#[derive(Debug)]
pub struct JoinedFlightHandle<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    inner: Arc<Mutex<ScanCoordinatorInner<K, V>>>,
    key: K,
    flight: Arc<InFlightScan<V>>,
}

impl<K, V> JoinedFlightHandle<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// The cache key this handle joined on.
    pub const fn key(&self) -> &K {
        &self.key
    }

    /// Poll for completion without blocking, transparently forwarding across
    /// bounded [`FlightOutcome::Superseded`] transitions.
    pub fn poll(&mut self) -> Option<Result<V, String>> {
        for _ in 0..MAX_SUPERSEDED_HOPS {
            let outcome = lock_unpoison(&self.flight.state).clone();
            match outcome {
                None => return None,
                Some(FlightOutcome::Done(res)) => return Some(res),
                Some(FlightOutcome::Superseded(next)) => {
                    next.active_waiters.fetch_add(1, Ordering::AcqRel);
                    let old = std::mem::replace(&mut self.flight, next);
                    release_waiter(&self.inner, &self.key, &old);
                }
            }
        }
        Some(Err("scan superseded too many times".to_owned()))
    }
}

impl<K, V> Drop for JoinedFlightHandle<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        release_waiter(&self.inner, &self.key, &self.flight);
    }
}

/// Outcome of a normal (non-cancelling) external entry into [`ScanCoordinator`].
#[derive(Debug)]
pub enum ExternalFlightStart<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// A fresh cached snapshot (or clean ancestor slice) was available.
    Cached(V),
    /// An in-flight scan for this key is already running; poll until it finishes.
    Joined(JoinedFlightHandle<K, V>),
    /// No fresh cache or running scan existed; caller owns starting the scan.
    Owned(ExternalFlightHandle<K, V>),
}

struct WaiterGuard<'a, K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    inner: &'a Mutex<ScanCoordinatorInner<K, V>>,
    key: &'a K,
    flight: Arc<InFlightScan<V>>,
}

impl<K, V> Drop for WaiterGuard<'_, K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        release_waiter(self.inner, self.key, &self.flight);
    }
}

struct WorkerPanicGuard<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    inner: Arc<Mutex<ScanCoordinatorInner<K, V>>>,
    key: K,
    flight: Arc<InFlightScan<V>>,
    completed: bool,
}

impl<K, V> Drop for WorkerPanicGuard<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        if !self.completed {
            resolve_flight(
                &self.inner,
                &self.key,
                &self.flight,
                Err("scan worker panicked".to_owned()),
            );
        }
    }
}

/// 60s snapshot cache + single-flight coalescer for one host stream.
#[derive(Debug)]
pub struct ScanCoordinator<K, V> {
    inner: Arc<Mutex<ScanCoordinatorInner<K, V>>>,
}

impl<K, V> Default for ScanCoordinator<K, V> {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ScanCoordinatorInner::default())),
        }
    }
}

impl<K, V> ScanCoordinator<K, V>
where
    K: Eq + std::hash::Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Return a cached value if captured within `ttl`, pruning it if expired.
    pub fn get_fresh_with_ttl(&self, key: &K, ttl: Duration) -> Option<V> {
        let mut guard = self.inner.lock().ok()?;
        if let Some(entry) = guard.cache.get(key) {
            if entry.captured_at.elapsed() <= ttl {
                return Some(entry.value.clone());
            }
            guard.cache.remove(key);
        }
        None
    }

    /// Return a cached value if captured within [`SCAN_CACHE_TTL`].
    pub fn get_fresh(&self, key: &K) -> Option<V> {
        self.get_fresh_with_ttl(key, SCAN_CACHE_TTL)
    }

    /// Store a freshly measured snapshot under `key`.
    pub fn seed(&self, key: K, value: V) {
        let mut guard = lock_unpoison(&self.inner);
        guard.cache.insert(
            key,
            CacheEntry {
                value,
                captured_at: Instant::now(),
            },
        );
    }

    /// Clear all cached snapshots and increment the coordinator generation so
    /// any stale in-flight workers finishing later will not poison the cache.
    pub fn invalidate_all(&self) {
        let mut guard = lock_unpoison(&self.inner);
        guard.cache.clear();
        guard.generation = guard.generation.wrapping_add(1);
    }

    /// Normal (non-cancelling) external scan entry.
    ///
    /// 1. Fresh cache hit (`<= ttl`) -> [`ExternalFlightStart::Cached`].
    /// 2. Existing in-flight scan -> attaches without cancelling and returns
    ///    [`ExternalFlightStart::Joined`] (or [`ExternalFlightStart::Cached`]
    ///    if it just finished with `Ok`).
    /// 3. Otherwise installs a new external flight and returns
    ///    [`ExternalFlightStart::Owned`].
    pub fn join_or_begin_external(
        &self,
        key: &K,
        ttl: Duration,
    ) -> ExternalFlightStart<K, V> {
        loop {
            let existing = {
                let mut guard = lock_unpoison(&self.inner);
                if let Some(entry) = guard.cache.get(key) {
                    if entry.captured_at.elapsed() <= ttl {
                        return ExternalFlightStart::Cached(
                            entry.value.clone(),
                        );
                    }
                    guard.cache.remove(key);
                }
                if let Some(existing) = guard.inflight.get(key) {
                    existing.active_waiters.fetch_add(1, Ordering::AcqRel);
                    let res = Arc::clone(existing);
                    drop(guard);
                    res
                } else {
                    let flight =
                        Arc::new(InFlightScan::new(true, guard.generation, 0));
                    guard.inflight.insert(key.clone(), Arc::clone(&flight));
                    drop(guard);
                    return ExternalFlightStart::Owned(ExternalFlightHandle {
                        inner: Arc::clone(&self.inner),
                        key: key.clone(),
                        flight,
                        finished: false,
                    });
                }
            };

            if let Some(start) = self.inspect_joined_flight(key, existing) {
                return start;
            }
        }
    }

    fn inspect_joined_flight(
        &self,
        key: &K,
        mut flight: Arc<InFlightScan<V>>,
    ) -> Option<ExternalFlightStart<K, V>> {
        for _ in 0..MAX_SUPERSEDED_HOPS {
            let snapshot = lock_unpoison(&flight.state).clone();
            match snapshot {
                None => {
                    return Some(ExternalFlightStart::Joined(
                        JoinedFlightHandle {
                            inner: Arc::clone(&self.inner),
                            key: key.clone(),
                            flight,
                        },
                    ));
                }
                Some(FlightOutcome::Done(Ok(val))) => {
                    release_waiter(&self.inner, key, &flight);
                    return Some(ExternalFlightStart::Cached(val));
                }
                Some(FlightOutcome::Done(Err(_))) => {
                    release_waiter(&self.inner, key, &flight);
                    return None;
                }
                Some(FlightOutcome::Superseded(next)) => {
                    next.active_waiters.fetch_add(1, Ordering::AcqRel);
                    let old = std::mem::replace(&mut flight, next);
                    release_waiter(&self.inner, key, &old);
                }
            }
        }
        release_waiter(&self.inner, key, &flight);
        None
    }

    /// Force-register a new external scan for `key`, cancelling any previous
    /// in-flight worker for `key` and forwarding its waiters to the new flight.
    ///
    /// Use this ONLY for explicit forced refreshes (user rescan, option toggle,
    /// or post-deletion invalidation). Normal callers should use
    /// [`Self::join_or_begin_external`].
    pub fn begin_external_flight(&self, key: K) -> ExternalFlightHandle<K, V> {
        let (flight, prev) = {
            let mut guard = lock_unpoison(&self.inner);
            guard.cache.remove(&key);
            let flight = Arc::new(InFlightScan::new(true, guard.generation, 0));
            let prev = guard.inflight.insert(key.clone(), Arc::clone(&flight));
            drop(guard);
            (flight, prev)
        };
        supersede_previous(prev, &flight);
        ExternalFlightHandle {
            inner: Arc::clone(&self.inner),
            key,
            flight,
            finished: false,
        }
    }

    /// Atomically invalidate all cached snapshots (bumping generation) and
    /// install a forced replacement external flight for `key`.
    pub fn replace_external_flight(
        &self,
        key: K,
    ) -> ExternalFlightHandle<K, V> {
        let (flight, prev) = {
            let mut guard = lock_unpoison(&self.inner);
            guard.cache.clear();
            guard.generation = guard.generation.wrapping_add(1);
            let flight = Arc::new(InFlightScan::new(true, guard.generation, 0));
            let prev = guard.inflight.insert(key.clone(), Arc::clone(&flight));
            drop(guard);
            (flight, prev)
        };
        supersede_previous(prev, &flight);
        ExternalFlightHandle {
            inner: Arc::clone(&self.inner),
            key,
            flight,
            finished: false,
        }
    }

    /// Return a fresh cached snapshot, join an existing in-flight scan, or
    /// spawn one coalesced worker running `scan_fn`.
    pub fn get_or_scan_with<F>(
        &self,
        key: &K,
        caller_cancel: &AtomicBool,
        ttl: Duration,
        scan_fn: F,
    ) -> Result<V, String>
    where
        F: FnOnce(Arc<AtomicBool>) -> Result<V, String> + Send + 'static,
    {
        if caller_cancel.load(Ordering::Acquire) {
            return Err(SCAN_CANCELLED_SENTINEL.to_owned());
        }
        let (flight, spawn_worker) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "scan coordinator lock poisoned".to_owned())?;
            if let Some(entry) = guard.cache.get(key) {
                if entry.captured_at.elapsed() <= ttl {
                    return Ok(entry.value.clone());
                }
                guard.cache.remove(key);
            }
            if let Some(existing) = guard.inflight.get(key) {
                existing.active_waiters.fetch_add(1, Ordering::AcqRel);
                let res = (Arc::clone(existing), false);
                drop(guard);
                res
            } else {
                let flight =
                    Arc::new(InFlightScan::new(false, guard.generation, 1));
                guard.inflight.insert(key.clone(), Arc::clone(&flight));
                drop(guard);
                (flight, true)
            }
        };

        if spawn_worker {
            self.spawn_worker_thread(key, &flight, scan_fn);
        }

        self.wait_for_flight(key, flight, caller_cancel)
    }

    fn spawn_worker_thread<F>(
        &self,
        key: &K,
        flight: &Arc<InFlightScan<V>>,
        scan_fn: F,
    ) where
        F: FnOnce(Arc<AtomicBool>) -> Result<V, String> + Send + 'static,
    {
        let key_done = key.clone();
        let inner_ref = Arc::clone(&self.inner);
        let inner_flight = Arc::clone(flight);
        let cancel_flag = Arc::clone(&flight.worker_cancel);
        let spawned = std::thread::Builder::new()
            .name("ruum-scan-coalesce".to_owned())
            .spawn(move || {
                let mut panic_guard = WorkerPanicGuard {
                    inner: inner_ref,
                    key: key_done,
                    flight: inner_flight,
                    completed: false,
                };
                let outcome = scan_fn(cancel_flag);
                resolve_flight(
                    &panic_guard.inner,
                    &panic_guard.key,
                    &panic_guard.flight,
                    outcome,
                );
                panic_guard.completed = true;
            });
        if let Err(err) = spawned {
            resolve_flight(
                &self.inner,
                key,
                flight,
                Err(format!("failed to spawn scan worker: {err}")),
            );
        }
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "Condvar::wait_timeout consumes the MutexGuard atomically while waiting"
    )]
    fn wait_for_flight(
        &self,
        key: &K,
        flight: Arc<InFlightScan<V>>,
        caller_cancel: &AtomicBool,
    ) -> Result<V, String> {
        let mut waiter = WaiterGuard {
            inner: &self.inner,
            key,
            flight,
        };
        let mut hops = 0_usize;

        loop {
            if caller_cancel.load(Ordering::Acquire) {
                return Err(SCAN_CANCELLED_SENTINEL.to_owned());
            }
            let outcome = {
                let guard = waiter
                    .flight
                    .state
                    .lock()
                    .map_err(|_| "scan flight lock poisoned".to_owned())?;
                if let Some(ref existing) = *guard {
                    Some(existing.clone())
                } else {
                    let (after_wait, _) = waiter
                        .flight
                        .cv
                        .wait_timeout(guard, WAIT_POLL_INTERVAL)
                        .map_err(|_| "scan flight lock poisoned".to_owned())?;
                    after_wait.clone()
                }
            };
            match outcome {
                None => {}
                Some(FlightOutcome::Done(res)) => return res,
                Some(FlightOutcome::Superseded(next)) => {
                    hops += 1;
                    if hops > MAX_SUPERSEDED_HOPS {
                        return Err("scan superseded too many times".to_owned());
                    }
                    // Register waiter on `next` BEFORE releasing `old`.
                    next.active_waiters.fetch_add(1, Ordering::AcqRel);
                    let old = std::mem::replace(&mut waiter.flight, next);
                    release_waiter(&self.inner, key, &old);
                }
            }
        }
    }
}

fn supersede_previous<T>(
    prev: Option<Arc<InFlightScan<T>>>,
    replacement: &Arc<InFlightScan<T>>,
) {
    if let Some(old) = prev {
        old.worker_cancel.store(true, Ordering::Release);
        let should_notify = {
            let mut st = lock_unpoison(&old.state);
            if st.is_none() {
                *st = Some(FlightOutcome::Superseded(Arc::clone(replacement)));
                true
            } else {
                false
            }
        };
        if should_notify {
            old.cv.notify_all();
        }
    }
}

const fn local_paths_case_insensitive() -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
}

fn components_match_ci(left: Component<'_>, right: Component<'_>) -> bool {
    match (left, right) {
        (Component::RootDir, Component::RootDir)
        | (Component::CurDir, Component::CurDir)
        | (Component::ParentDir, Component::ParentDir) => true,
        (Component::Prefix(a), Component::Prefix(b)) => a
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
        (Component::Normal(a), Component::Normal(b)) => {
            a == b
                || a.to_str()
                    .zip(b.to_str())
                    .is_some_and(|(sa, sb)| sa.eq_ignore_ascii_case(sb))
        }
        _ => false,
    }
}

fn strip_ancestor_rel(
    target: &Path,
    ancestor: &Path,
    case_insensitive: bool,
) -> Option<PathBuf> {
    if !case_insensitive {
        let rel = target.strip_prefix(ancestor).ok()?;
        return Some(rel.to_path_buf());
    }
    let mut target_it = target.components();
    for anc_comp in ancestor.components() {
        let tgt_comp = target_it.next()?;
        if !components_match_ci(anc_comp, tgt_comp) {
            return None;
        }
    }
    Some(target_it.collect())
}

enum AncestorMatch {
    Exact(Arc<Node>),
    Subtree {
        ancestor: Arc<Node>,
        rel: PathBuf,
        case_insensitive: bool,
    },
}

impl AncestorMatch {
    fn materialize(self) -> Option<Arc<Node>> {
        match self {
            Self::Exact(tree) => Some(tree),
            Self::Subtree {
                ancestor,
                rel,
                case_insensitive,
            } => {
                let sub = ancestor
                    .find_relative_dir_clean_for_os(&rel, case_insensitive)?;
                let mut sliced = sub.clone();
                sliced.reclaim = None;
                Some(Arc::new(sliced))
            }
        }
    }
}

fn lookup_fresh_or_ancestor_locked(
    guard: &mut ScanCoordinatorInner<PathBuf, Arc<Node>>,
    key: &Path,
    ttl: Duration,
    case_insensitive: bool,
) -> Option<AncestorMatch> {
    // O(1) exact hit path first.
    if let Some(entry) = guard.cache.get(key) {
        if entry.captured_at.elapsed() <= ttl {
            return Some(AncestorMatch::Exact(Arc::clone(&entry.value)));
        }
        guard.cache.remove(key);
    }

    // Prune expired cache entries before scanning for fresh ancestors.
    guard
        .cache
        .retain(|_, entry| entry.captured_at.elapsed() <= ttl);

    let mut candidates: Vec<(&PathBuf, PathBuf, usize)> = guard
        .cache
        .keys()
        .filter_map(|anc_key| {
            let rel = strip_ancestor_rel(key, anc_key, case_insensitive)?;
            let depth = anc_key.components().count();
            Some((anc_key, rel, depth))
        })
        .collect();
    // Deepest fresh ancestor wins (shortest relative tail).
    candidates.sort_by_key(|(_, _, depth)| std::cmp::Reverse(*depth));

    for (anc_key, rel, _) in candidates {
        let Some(entry) = guard.cache.get(anc_key) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            return Some(AncestorMatch::Exact(Arc::clone(&entry.value)));
        }
        if entry
            .value
            .find_relative_dir_clean_for_os(&rel, case_insensitive)
            .is_some()
        {
            return Some(AncestorMatch::Subtree {
                ancestor: Arc::clone(&entry.value),
                rel,
                case_insensitive,
            });
        }
    }
    None
}

impl LocalScanCoordinator {
    /// Return a fresh exact cached tree or a clean cloned subtree sliced from
    /// the deepest fresh ancestor cached within `ttl`.
    pub fn get_fresh_or_ancestor_with_ttl(
        &self,
        key: &Path,
        ttl: Duration,
    ) -> Option<Arc<Node>> {
        self.get_fresh_or_ancestor_for_os(
            key,
            ttl,
            local_paths_case_insensitive(),
        )
    }

    fn get_fresh_or_ancestor_for_os(
        &self,
        key: &Path,
        ttl: Duration,
        case_insensitive: bool,
    ) -> Option<Arc<Node>> {
        let matched = {
            let mut guard = self.inner.lock().ok()?;
            lookup_fresh_or_ancestor_locked(
                &mut guard,
                key,
                ttl,
                case_insensitive,
            )?
        };
        // Materialize (clone subtree) outside the coordinator lock.
        matched.materialize()
    }

    /// Return a fresh exact cached tree or clean ancestor subtree within
    /// [`SCAN_CACHE_TTL`].
    pub fn get_fresh_or_ancestor(&self, key: &Path) -> Option<Arc<Node>> {
        self.get_fresh_or_ancestor_with_ttl(key, SCAN_CACHE_TTL)
    }

    /// Normal (non-cancelling) external entry for local paths that also checks
    /// clean fresh ancestor subtrees before joining or starting a scan.
    pub fn join_or_begin_external_local(
        &self,
        key: &Path,
        ttl: Duration,
    ) -> ExternalFlightStart<PathBuf, Arc<Node>> {
        let key_buf = key.to_path_buf();
        let ci = local_paths_case_insensitive();
        loop {
            enum Step {
                Hit(AncestorMatch),
                Existing(Arc<InFlightScan<Arc<Node>>>),
                Owned(ExternalFlightHandle<PathBuf, Arc<Node>>),
            }

            let step = {
                let mut guard = lock_unpoison(&self.inner);
                if let Some(matched) =
                    lookup_fresh_or_ancestor_locked(&mut guard, key, ttl, ci)
                {
                    drop(guard);
                    Step::Hit(matched)
                } else if let Some(existing) = guard.inflight.get(key) {
                    existing.active_waiters.fetch_add(1, Ordering::AcqRel);
                    let res = Step::Existing(Arc::clone(existing));
                    drop(guard);
                    res
                } else {
                    let flight =
                        Arc::new(InFlightScan::new(true, guard.generation, 0));
                    guard.inflight.insert(key_buf.clone(), Arc::clone(&flight));
                    drop(guard);
                    Step::Owned(ExternalFlightHandle {
                        inner: Arc::clone(&self.inner),
                        key: key_buf.clone(),
                        flight,
                        finished: false,
                    })
                }
            };

            match step {
                Step::Hit(matched) => {
                    if let Some(tree) = matched.materialize() {
                        return ExternalFlightStart::Cached(tree);
                    }
                }
                Step::Owned(handle) => {
                    return ExternalFlightStart::Owned(handle);
                }
                Step::Existing(flight) => {
                    if let Some(start) =
                        self.inspect_joined_flight(&key_buf, flight)
                    {
                        return start;
                    }
                }
            }
        }
    }

    /// Return a fresh exact or ancestor-sliced local tree, join an existing
    /// in-flight scan for `key`, or spawn one coalesced worker.
    pub fn get_or_scan_with_ancestor<F>(
        &self,
        key: &Path,
        caller_cancel: &AtomicBool,
        ttl: Duration,
        scan_fn: F,
    ) -> Result<Arc<Node>, String>
    where
        F: FnOnce(Arc<AtomicBool>) -> Result<Arc<Node>, String>
            + Send
            + 'static,
    {
        if caller_cancel.load(Ordering::Acquire) {
            return Err(SCAN_CANCELLED_SENTINEL.to_owned());
        }
        let key_buf = key.to_path_buf();
        let ci = local_paths_case_insensitive();
        let (matched_opt, flight_opt, spawn_worker) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "scan coordinator lock poisoned".to_owned())?;
            if let Some(matched) =
                lookup_fresh_or_ancestor_locked(&mut guard, key, ttl, ci)
            {
                drop(guard);
                (Some(matched), None, false)
            } else if let Some(existing) = guard.inflight.get(key) {
                existing.active_waiters.fetch_add(1, Ordering::AcqRel);
                let res = (None, Some(Arc::clone(existing)), false);
                drop(guard);
                res
            } else {
                let flight =
                    Arc::new(InFlightScan::new(false, guard.generation, 1));
                guard.inflight.insert(key_buf.clone(), Arc::clone(&flight));
                drop(guard);
                (None, Some(flight), true)
            }
        };

        if let Some(matched) = matched_opt
            && let Some(tree) = matched.materialize()
        {
            return Ok(tree);
        }

        let Some(flight) = flight_opt else {
            return self.get_or_scan_with(
                &key_buf,
                caller_cancel,
                ttl,
                scan_fn,
            );
        };
        if spawn_worker {
            self.spawn_worker_thread(&key_buf, &flight, scan_fn);
        }
        self.wait_for_flight(&key_buf, flight, caller_cancel)
    }
}

/// Normalize a local directory path key for 60s scan cache lookups, resolving
/// symlinks (such as macOS `/var` -> `/private/var`) and avoiding Windows
/// `\\?\` extended prefixes via [`dunce::canonicalize`].
pub fn normalize_local_cache_key(root: &Path) -> PathBuf {
    let normalized = normalize(root);
    if let Ok(canonical) = dunce::canonicalize(&normalized) {
        return normalize(&canonical);
    }
    // When the target path does not exist (e.g. already deleted during
    // external cleanup), canonicalize the nearest existing ancestor so
    // symlinked prefixes like macOS `/var` -> `/private/var` still match.
    let mut missing = Vec::new();
    let mut cursor = normalized.as_path();
    while let Some(name) = cursor.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
        if let Ok(mut canonical) = dunce::canonicalize(cursor) {
            for segment in missing.into_iter().rev() {
                canonical.push(segment);
            }
            return normalize(&canonical);
        }
    }
    normalized
}

/// Normalize a remote SSH root path into a stable cache key per profile.
pub fn normalize_remote_cache_key(root: Option<&Path>) -> String {
    let raw = root
        .and_then(|p| p.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("~");
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Local filesystem 60s cache + single-flight coalescer (`HostStreamId::Local`).
pub type LocalScanCoordinator = ScanCoordinator<PathBuf, Arc<Node>>;

/// Single SSH profile's isolated 60s cache + single-flight coalescer.
pub type RemoteHostScanCoordinator = ScanCoordinator<String, Arc<Snapshot>>;

/// N-way isolated remote coordinator registry: every `profile_id` (`"srv-1"`,
/// `"srv-2"`, ...) gets its own independent lock, cache, and single-flight map.
#[derive(Debug, Default)]
pub struct RemoteScanCoordinators {
    by_profile: Mutex<FxHashMap<String, Arc<RemoteHostScanCoordinator>>>,
}

impl RemoteScanCoordinators {
    pub fn for_profile(
        &self,
        profile_id: &str,
    ) -> Arc<RemoteHostScanCoordinator> {
        let mut guard = lock_unpoison(&self.by_profile);
        Arc::clone(
            guard.entry(profile_id.to_owned()).or_insert_with(|| {
                Arc::new(RemoteHostScanCoordinator::default())
            }),
        )
    }

    pub fn invalidate_profile(&self, profile_id: &str) {
        let coord = {
            let Ok(guard) = self.by_profile.lock() else {
                return;
            };
            guard.get(profile_id).map(Arc::clone)
        };
        if let Some(coord) = coord {
            coord.invalidate_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;
    use crate::classify::Reclaim;
    use crate::tree::{Metric, NodeKind, aggregate};

    #[test]
    fn normal_join_or_begin_external_waits_without_cancelling_running_worker() {
        let coord = Arc::new(LocalScanCoordinator::default());
        let key = PathBuf::from("/tmp/join-no-cancel");
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::new(AtomicBool::new(false));

        let c1 = Arc::clone(&coord);
        let k1 = key.clone();
        let started_w = Arc::clone(&started);
        let release_w = Arc::clone(&release);
        let cancel_seen = Arc::clone(&worker_cancelled);
        let worker_thread = std::thread::spawn(move || {
            let caller_cancel = AtomicBool::new(false);
            c1.get_or_scan_with(
                &k1,
                &caller_cancel,
                SCAN_CACHE_TTL,
                move |wc| {
                    started_w.wait();
                    while !release_w.load(Ordering::Acquire) {
                        if wc.load(Ordering::Acquire) {
                            cancel_seen.store(true, Ordering::Release);
                            return Err(SCAN_CANCELLED_SENTINEL.to_owned());
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let mut root = Node::directory("joined");
                    root.bytes = 12_345;
                    Ok(Arc::new(root))
                },
            )
        });

        started.wait();

        // Normal external entry MUST join instead of cancelling the worker.
        let mut joined =
            match coord.join_or_begin_external(&key, SCAN_CACHE_TTL) {
                ExternalFlightStart::Joined(handle) => handle,
                other => panic!("expected Joined, got {other:?}"),
            };
        assert!(joined.poll().is_none());
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !worker_cancelled.load(Ordering::Acquire),
            "normal join_or_begin_external must never cancel an in-flight scan"
        );

        release.store(true, Ordering::Release);
        let worker_res = worker_thread.join().unwrap().expect("worker ok");
        assert_eq!(worker_res.bytes, 12_345);

        let joined_res = joined
            .poll()
            .expect("joined handle ready")
            .expect("joined ok");
        assert_eq!(joined_res.bytes, 12_345);
        assert_eq!(coord.get_fresh(&key).unwrap().bytes, 12_345);
    }

    #[test]
    fn forced_begin_external_flight_cancels_stale_worker_and_forwards_waiters()
    {
        let coord = Arc::new(LocalScanCoordinator::default());
        let key = PathBuf::from("/tmp/force-supersede");
        let started = Arc::new(Barrier::new(2));
        let worker_saw_cancel = Arc::new(AtomicBool::new(false));
        let stale_done = Arc::new(AtomicBool::new(false));

        let c1 = Arc::clone(&coord);
        let k1 = key.clone();
        let started_w = Arc::clone(&started);
        let saw_cancel_w = Arc::clone(&worker_saw_cancel);
        let stale_done_w = Arc::clone(&stale_done);
        let waiter_thread = std::thread::spawn(move || {
            let caller_cancel = AtomicBool::new(false);
            c1.get_or_scan_with(
                &k1,
                &caller_cancel,
                SCAN_CACHE_TTL,
                move |wc| {
                    started_w.wait();
                    while !wc.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    saw_cancel_w.store(true, Ordering::Release);
                    stale_done_w.store(true, Ordering::Release);
                    Err(SCAN_CANCELLED_SENTINEL.to_owned())
                },
            )
        });

        started.wait();

        // Forced replacement cancels old worker and forwards waiters to new flight.
        let new_flight = coord.begin_external_flight(key.clone());

        let deadline = Instant::now() + Duration::from_secs(2);
        while !stale_done.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            worker_saw_cancel.load(Ordering::Acquire),
            "stale worker must observe cancellation"
        );
        // Allow stale worker's resolve_flight to run and verify it cannot
        // clobber `FlightOutcome::Superseded(new_flight)`.
        std::thread::sleep(Duration::from_millis(25));

        let mut fresh = Node::directory("fresh");
        fresh.bytes = 99_999;
        new_flight.finish(Ok(Arc::new(fresh)));

        let forwarded = waiter_thread
            .join()
            .unwrap()
            .expect("waiter must receive forwarded replacement tree");
        assert_eq!(forwarded.bytes, 99_999);
        assert_eq!(coord.get_fresh(&key).unwrap().bytes, 99_999);
    }

    #[test]
    fn invalidate_all_prevents_stale_flight_and_alias_cache_poisoning() {
        let coord = LocalScanCoordinator::default();
        let key = PathBuf::from("/tmp/gen-guard");
        let alias = PathBuf::from("/tmp/gen-guard-alias");
        let stale_flight = coord.begin_external_flight(key.clone());

        // Invalidation bumps generation while `stale_flight` is still running.
        coord.invalidate_all();

        let mut stale = Node::directory("stale");
        stale.bytes = 1111;
        assert!(
            !stale_flight
                .seed_alias_if_current(alias.clone(), Arc::new(stale.clone())),
            "stale flight must not seed alias after invalidate_all"
        );
        stale_flight.finish(Ok(Arc::new(stale)));

        assert!(
            coord.get_fresh(&key).is_none(),
            "stale completion must not poison cache after invalidate_all"
        );
        assert!(coord.get_fresh(&alias).is_none());

        // Current flight after invalidation DOES populate both primary and alias.
        let current = coord.begin_external_flight(key.clone());
        let mut ok_tree = Node::directory("ok");
        ok_tree.bytes = 2222;
        let ok_arc = Arc::new(ok_tree);
        assert!(
            current.seed_alias_if_current(alias.clone(), Arc::clone(&ok_arc))
        );
        current.finish(Ok(ok_arc));
        assert_eq!(coord.get_fresh(&key).unwrap().bytes, 2222);
        assert_eq!(coord.get_fresh(&alias).unwrap().bytes, 2222);
    }

    #[test]
    fn ancestor_subtree_slicing_resets_reclaim_and_rejects_errors_symlinks_and_ttl()
     {
        let coord = LocalScanCoordinator::default();
        let parent_key = PathBuf::from("/Users/Alice");
        let child_key = PathBuf::from("/Users/Alice/Projects/App");
        let ci_child_key = PathBuf::from("/users/alice/projects/app");
        let err_child_key = PathBuf::from("/Users/Alice/Secret/Sub");
        let link_key = PathBuf::from("/Users/Alice/SymDir");

        let mut root = Node::directory("Alice");
        let mut projects = Node::directory("Projects");
        let mut app = Node::directory("App");
        app.reclaim = Some(Reclaim::BuildOutput);
        app.children
            .push(Node::entry("bundle.o", NodeKind::File, 8192));
        projects.children.push(app);

        let mut secret = Node::directory("Secret");
        secret.read_error = true;
        secret.children.push(Node::directory("Sub"));

        root.children.push(projects);
        root.children.push(secret);
        root.children
            .push(Node::entry("SymDir", NodeKind::Symlink, 0));
        aggregate(&mut root, Metric::Bytes);
        // Re-apply reclaim on `App` after aggregate to verify reset on slice.
        if let Some(p) =
            root.children.iter_mut().find(|c| &*c.name == "Projects")
            && let Some(a) = p.children.iter_mut().find(|c| &*c.name == "App")
        {
            a.reclaim = Some(Reclaim::BuildOutput);
        }

        coord.seed(parent_key, Arc::new(root));

        let sliced = coord
            .get_fresh_or_ancestor_with_ttl(&child_key, SCAN_CACHE_TTL)
            .expect("clean ancestor slice hit");
        assert_eq!(&*sliced.name, "App");
        assert_eq!(sliced.bytes, 8192);
        assert_eq!(
            sliced.reclaim, None,
            "sliced root must reset inherited reclaim classification"
        );

        // Case-insensitive lookup works on macOS/Windows mode and fails in Linux mode.
        assert!(
            coord
                .get_fresh_or_ancestor_for_os(
                    &ci_child_key,
                    SCAN_CACHE_TTL,
                    true,
                )
                .is_some()
        );
        assert!(
            coord
                .get_fresh_or_ancestor_for_os(
                    &ci_child_key,
                    SCAN_CACHE_TTL,
                    false,
                )
                .is_none()
        );

        // Rejects intermediate `read_error` and symlinks.
        assert!(coord.get_fresh_or_ancestor(&err_child_key).is_none());
        assert!(coord.get_fresh_or_ancestor(&link_key).is_none());

        // Rejects expired TTL (`Duration::ZERO` after any elapsed time).
        std::thread::sleep(Duration::from_millis(2));
        assert!(
            coord
                .get_fresh_or_ancestor_with_ttl(&child_key, Duration::ZERO)
                .is_none()
        );
    }

    #[test]
    fn normalize_remote_cache_key_collapses_root_slashes_and_defaults() {
        assert_eq!(normalize_remote_cache_key(None), "~");
        assert_eq!(normalize_remote_cache_key(Some(Path::new(""))), "~");
        assert_eq!(normalize_remote_cache_key(Some(Path::new("/"))), "/");
        assert_eq!(normalize_remote_cache_key(Some(Path::new("//"))), "/");
        assert_eq!(normalize_remote_cache_key(Some(Path::new("///"))), "/");
        assert_eq!(
            normalize_remote_cache_key(Some(Path::new("/var/log/"))),
            "/var/log"
        );
    }

    #[test]
    fn scan_coordinators_isolate_local_and_multiple_ssh_hosts_independently() {
        let local = LocalScanCoordinator::default();
        let remotes = RemoteScanCoordinators::default();
        let key_local = normalize_local_cache_key(Path::new("/tmp/root"));
        let key_r1 = normalize_remote_cache_key(Some(Path::new("/srv1/")));
        let key_r2 = normalize_remote_cache_key(Some(Path::new("/srv2")));
        assert_eq!(key_r1, "/srv1");
        assert_eq!(key_r2, "/srv2");

        let make_remote_snap = |host: &str| {
            let mut tree = Node::directory(host);
            tree.children
                .push(Node::entry("file.bin", NodeKind::File, 512));
            aggregate(&mut tree, Metric::Bytes);
            Arc::new(Snapshot {
                header: crate::remote::Header::new(
                    PathBuf::from(format!("/{host}")),
                    None,
                    "linux".to_owned(),
                    None,
                ),
                tree,
                docker: crate::docker_adapter::DockerProbeStatus::NotInstalled,
            })
        };

        let local_calls = Arc::new(AtomicUsize::new(0));
        let r1_calls = Arc::new(AtomicUsize::new(0));
        let r2_calls = Arc::new(AtomicUsize::new(0));
        let cancel = AtomicBool::new(false);

        let local_calls_c = Arc::clone(&local_calls);
        let t_local = local
            .get_or_scan_with(&key_local, &cancel, SCAN_CACHE_TTL, move |_| {
                local_calls_c.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(Node::directory("local")))
            })
            .expect("local scan");
        assert_eq!(t_local.name.as_ref(), "local");

        // Host 1 blocks briefly while Host 2 runs freely.
        let r1_started = Arc::new(Barrier::new(2));
        let r1_release = Arc::new(AtomicBool::new(false));
        let r1_started_w = Arc::clone(&r1_started);
        let r1_release_w = Arc::clone(&r1_release);
        let r1_calls_w = Arc::clone(&r1_calls);
        let remotes_c1 = remotes.for_profile("srv-1");
        let snap1_expected = make_remote_snap("srv-1");
        let k1 = key_r1.clone();
        let h1 = std::thread::spawn(move || {
            let cancel1 = AtomicBool::new(false);
            remotes_c1.get_or_scan_with(
                &k1,
                &cancel1,
                SCAN_CACHE_TTL,
                move |_| {
                    r1_calls_w.fetch_add(1, Ordering::SeqCst);
                    r1_started_w.wait();
                    while !r1_release_w.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Ok(snap1_expected)
                },
            )
        });

        r1_started.wait();
        let r2_calls_w = Arc::clone(&r2_calls);
        let snap2_expected = make_remote_snap("srv-2");
        let snap2 = remotes
            .for_profile("srv-2")
            .get_or_scan_with(&key_r2, &cancel, SCAN_CACHE_TTL, move |_| {
                r2_calls_w.fetch_add(1, Ordering::SeqCst);
                Ok(snap2_expected)
            })
            .expect("srv-2 must finish independently while srv-1 is busy");
        assert_eq!(snap2.tree.name.as_ref(), "srv-2");

        r1_release.store(true, Ordering::Release);
        let snap1 = h1.join().expect("h1 join").expect("srv-1 ok");
        assert_eq!(snap1.tree.name.as_ref(), "srv-1");

        remotes.invalidate_profile("srv-1");
        assert!(remotes.for_profile("srv-1").get_fresh(&key_r1).is_none());
        assert!(remotes.for_profile("srv-2").get_fresh(&key_r2).is_some());
        assert!(local.get_fresh(&key_local).is_some());
        assert_eq!(local_calls.load(Ordering::Acquire), 1);
        assert_eq!(r1_calls.load(Ordering::Acquire), 1);
        assert_eq!(r2_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn scan_coordinator_60s_cache_coalescing_and_waiter_safe_cancel() {
        let coord = Arc::new(LocalScanCoordinator::default());
        let key = PathBuf::from("/tmp/coalesce-root");
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_started = Arc::new(Barrier::new(2));
        let release_worker = Arc::new(AtomicBool::new(false));
        let worker_saw_cancel = Arc::new(AtomicBool::new(false));

        let c1 = Arc::clone(&coord);
        let k1 = key.clone();
        let calls_w = Arc::clone(&calls);
        let started_w = Arc::clone(&worker_started);
        let release_w = Arc::clone(&release_worker);
        let saw_cancel_w = Arc::clone(&worker_saw_cancel);
        let t_owner = std::thread::spawn(move || {
            let cancel_owner = AtomicBool::new(false);
            c1.get_or_scan_with(
                &k1,
                &cancel_owner,
                SCAN_CACHE_TTL,
                move |worker_cancel| {
                    calls_w.fetch_add(1, Ordering::SeqCst);
                    started_w.wait();
                    while !release_w.load(Ordering::Acquire) {
                        if worker_cancel.load(Ordering::Acquire) {
                            saw_cancel_w.store(true, Ordering::Release);
                            return Err("aborted".to_owned());
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Ok(Arc::new(Node::directory("coalesced")))
                },
            )
        });

        worker_started.wait();

        let c2 = Arc::clone(&coord);
        let k2 = key.clone();
        let waiter_cancel = Arc::new(AtomicBool::new(false));
        let waiter_cancel_bg = Arc::clone(&waiter_cancel);
        let t_cancelling = std::thread::spawn(move || {
            c2.get_or_scan_with(&k2, &waiter_cancel_bg, SCAN_CACHE_TTL, |_| {
                unreachable!("must coalesce onto existing worker")
            })
        });
        std::thread::sleep(Duration::from_millis(20));
        waiter_cancel.store(true, Ordering::Release);
        let err = t_cancelling
            .join()
            .expect("join waiter")
            .expect_err("cancelled waiter fails");
        assert!(crate::ai::is_ai_cancelled_error(&err));

        std::thread::sleep(Duration::from_millis(20));
        assert!(!worker_saw_cancel.load(Ordering::Acquire));
        release_worker.store(true, Ordering::Release);
        let owner_res = t_owner.join().expect("join owner").expect("owner ok");
        assert_eq!(owner_res.name.as_ref(), "coalesced");
        assert_eq!(calls.load(Ordering::Acquire), 1);

        let cancel_hit = AtomicBool::new(false);
        let hit = coord
            .get_or_scan_with(&key, &cancel_hit, SCAN_CACHE_TTL, |_| {
                unreachable!("60s cache must hit")
            })
            .expect("cache hit");
        assert_eq!(hit.name.as_ref(), "coalesced");
        assert!(coord.get_fresh_with_ttl(&key, Duration::ZERO).is_none());
    }

    #[test]
    fn local_scan_coordinator_external_flight_coalesces_survives_cancel_and_unblocks_on_drop()
     {
        let coord = Arc::new(LocalScanCoordinator::default());
        let key = normalize_local_cache_key(Path::new("/tmp/ext"));

        let flight = coord.begin_external_flight(key.clone());
        let scan_calls = Arc::new(AtomicUsize::new(0));

        let calls_w1 = Arc::clone(&scan_calls);
        let c1 = Arc::clone(&coord);
        let k1 = key.clone();
        let cancel_w1 = Arc::new(AtomicBool::new(false));
        let cancel_w1_bg = Arc::clone(&cancel_w1);
        let h1 = std::thread::spawn(move || {
            c1.get_or_scan_with(&k1, &cancel_w1_bg, SCAN_CACHE_TTL, move |_| {
                calls_w1.fetch_add(1, Ordering::Relaxed);
                Ok(Arc::new(Node::directory("unexpected")))
            })
        });

        let calls_w2 = Arc::clone(&scan_calls);
        let c2 = Arc::clone(&coord);
        let k2 = key.clone();
        let cancel_w2 = Arc::new(AtomicBool::new(false));
        let h2 = std::thread::spawn(move || {
            c2.get_or_scan_with(&k2, &cancel_w2, SCAN_CACHE_TTL, move |_| {
                calls_w2.fetch_add(1, Ordering::Relaxed);
                Ok(Arc::new(Node::directory("unexpected")))
            })
        });

        std::thread::sleep(Duration::from_millis(25));
        cancel_w1.store(true, Ordering::Release);
        assert!(crate::ai::is_ai_cancelled_error(
            &h1.join().unwrap().unwrap_err()
        ));

        let mut finished_tree = Node::directory("ext");
        finished_tree.bytes = 4096;
        flight.finish(Ok(Arc::new(finished_tree)));

        let res2 = h2
            .join()
            .unwrap()
            .expect("second waiter receives external result");
        assert_eq!(res2.bytes, 4096);
        assert_eq!(scan_calls.load(Ordering::Relaxed), 0);
        assert_eq!(coord.get_fresh(&key).unwrap().bytes, 4096);

        let key_drop = normalize_local_cache_key(Path::new("/tmp/ext-drop"));
        let dropped_flight = coord.begin_external_flight(key_drop.clone());
        let c3 = Arc::clone(&coord);
        let cancel_w3 = Arc::new(AtomicBool::new(false));
        let h3 = std::thread::spawn(move || {
            c3.get_or_scan_with(&key_drop, &cancel_w3, SCAN_CACHE_TTL, |_| {
                Ok(Arc::new(Node::directory("unexpected")))
            })
        });
        std::thread::sleep(Duration::from_millis(20));
        drop(dropped_flight);
        let err3 = h3.join().unwrap().unwrap_err();
        assert_eq!(err3, EXTERNAL_SCAN_CANCELLED);
        assert!(!crate::ai::is_ai_cancelled_error(&err3));
    }

    #[test]
    fn normalize_local_cache_key_canonicalizes_missing_path_ancestor() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let root_key = normalize_local_cache_key(temp.path());
        let missing = temp.path().join("missing/nested/file.bin");
        let missing_key = normalize_local_cache_key(&missing);
        assert!(
            missing_key.starts_with(&root_key),
            "expected {} to start with {}",
            missing_key.display(),
            root_key.display()
        );
        assert!(missing_key.ends_with(Path::new("missing/nested/file.bin")));
    }
}
