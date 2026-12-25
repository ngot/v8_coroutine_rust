//! The platform's foreground tasks: V8 posts work for an isolate (a `FinalizationRegistry`
//! cleanup, a Wasm compile callback, a GC job) to the platform instead of running it.
//!
//! [`init`](crate::init) starts a platform that hands every foreground task to this module, which
//! sends it one of two ways:
//!
//! - An isolate an embedder registered with [`register_isolate_sink`] (one it made itself, with
//!   its own thread and lock) has its tasks given to the sink, which runs them on the isolate's
//!   thread.
//! - Any other isolate has its tasks kept in a queue that [`pump_platform`](crate::pump_platform)
//!   runs, as the default platform does.
//!
//!   [`set_task_hook`] tells the isolate's owner when to pump, and [`next_task_due`] when the next
//!   delayed task is due, so it need not poll.
//!
//! Background (worker thread) tasks and jobs are not touched: the default platform runs them.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

/// Where the foreground tasks of one registered isolate go.
///
/// Called from any thread; the sink must run `task` on the thread that owns the isolate, with
/// the isolate locked, after `delay_in_seconds` (zero for none). A task that is dropped without
/// being run is freed.
pub trait IsolateTaskSink: Send + Sync + 'static {
    fn post(&self, task: v8::Task, delay_in_seconds: f64, non_nestable: bool);
}

/// Tasks waiting for one isolate: the ones ready now, in posting order, and the delayed ones by
/// due time.
pub(crate) struct Queue<T> {
    ready: VecDeque<T>,
    delayed: BTreeMap<(Instant, u64), T>,
    sequence: u64,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Queue { ready: VecDeque::new(), delayed: BTreeMap::new(), sequence: 0 }
    }
}

impl<T> Queue<T> {
    pub(crate) fn push(&mut self, task: T, delay: f64, now: Instant) {
        if delay > 0.0 && delay.is_finite() {
            self.sequence += 1;
            self.delayed.insert((now + Duration::from_secs_f64(delay.min(1.0e9)), self.sequence), task);
        } else {
            self.ready.push_back(task);
        }
    }

    /// When [`Self::pop`] next has a task: `now` for a ready one.
    fn next_due(&self, now: Instant) -> Option<Instant> {
        if !self.ready.is_empty() {
            return Some(now);
        }
        self.delayed.keys().next().map(|(at, _)| *at)
    }

    /// The next task to run at `now`: a ready one first, else the earliest delayed one that is due.
    pub(crate) fn pop(&mut self, now: Instant) -> Option<T> {
        if let Some(task) = self.ready.pop_front() {
            return Some(task);
        }
        let due = *self.delayed.keys().next().filter(|(at, _)| *at <= now)?;
        self.delayed.remove(&due)
    }
}

/// Everything the platform keeps for one isolate. Each has its own locks, so isolates on different
/// threads never wait for one another.
#[derive(Default)]
struct Slot {
    /// Taken (before `sink`) by every post and by registration, so a task is either queued before
    /// the sink is set, and handed to it then, or sent to it directly.
    queue: Mutex<Queue<v8::Task>>,
    sink: RwLock<Option<Arc<dyn IsolateTaskSink>>>,
    hook: RwLock<Option<TaskHook>>,
    /// The tasks in `queue`, readable without its lock: an idle pump costs one load.
    pending: AtomicUsize,
    /// Set when the isolate is forgotten, for the cached `Arc` a thread may still hold.
    dead: AtomicBool,
}

type TaskHook = Arc<dyn Fn() + Send + Sync>;

type Slots = RwLock<HashMap<usize, Arc<Slot>>>;

static SLOTS: LazyLock<Slots> = LazyLock::new(Default::default);

thread_local! {
    /// The slot this thread pumped last: a thread pumps its own isolate, so it is almost always it.
    static LAST: RefCell<Option<(usize, Arc<Slot>)>> = const { RefCell::new(None) };
}

// A panic never happens while one of these locks is held, so poisoning means nothing here.
fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn slot_of(key: usize, create: bool) -> Option<Arc<Slot>> {
    if let Some(slot) = read(&SLOTS).get(&key) {
        return Some(slot.clone());
    }
    create.then(|| write(&SLOTS).entry(key).or_default().clone())
}

/// A slot that takes nothing: what a gone isolate leaves behind.
fn tombstone() -> Arc<Slot> {
    let slot = Slot::default();
    slot.dead.store(true, Ordering::Release);
    Arc::new(slot)
}

/// The tombstones kept before the dead ones are swept; an address reused later is revived anyway.
const TOMBSTONE_LIMIT: usize = 4096;

/// Ends the isolate's slot and drops what it holds, unrun. A tombstone stays under its address,
/// so a task posted after this (a Wasm compile finishing on a worker thread, V8's own teardown)
/// is dropped instead of making a slot nothing would ever remove; [`revive`] clears it when an
/// isolate is made at that address again.
fn remove(key: usize) {
    let old = {
        let mut slots = write(&SLOTS);
        if slots.len() >= TOMBSTONE_LIMIT {
            slots.retain(|_, slot| !slot.dead.load(Ordering::Acquire));
        }
        slots.insert(key, tombstone())
    };
    if let Some(slot) = old {
        slot.dead.store(true, Ordering::Release);
        let queue = std::mem::take(&mut *locked(&slot.queue));
        slot.pending.store(0, Ordering::Release);
        let sink = write(&slot.sink).take();
        let hook = write(&slot.hook).take();
        drop((queue, sink, hook));
    }
}

/// The live slot for an isolate made at `key`, replacing a tombstone from an earlier isolate there.
fn revive(key: usize) -> Arc<Slot> {
    let mut slots = write(&SLOTS);
    let slot = slots.entry(key).or_default();
    if slot.dead.load(Ordering::Acquire) {
        *slot = Arc::default();
    }
    slot.clone()
}

/// Sends `isolate`'s foreground tasks to `sink` from now on. Returns false, changing nothing, when
/// the isolate already has a sink. Register before the isolate runs any script, and
/// [`unregister_isolate_sink`] before it is disposed.
pub fn register_isolate_sink(isolate: *mut c_void, sink: Arc<dyn IsolateTaskSink>) -> bool {
    let slot = revive(isolate as usize);
    let mut waiting = {
        let mut queue = locked(&slot.queue);
        let mut current = write(&slot.sink);
        if current.is_some() {
            return false;
        }
        *current = Some(sink.clone());
        slot.pending.store(0, Ordering::Release);
        std::mem::take(&mut *queue)
    };
    // What V8 posted before the registration is the sink's now.
    let now = Instant::now();
    while let Some(task) = waiting.pop(now) {
        sink.post(task, 0.0, false);
    }
    for ((at, _), task) in std::mem::take(&mut waiting.delayed) {
        sink.post(task, at.saturating_duration_since(now).as_secs_f64(), false);
    }
    true
}

/// Stops sending `isolate`'s tasks to its sink and drops what was queued for it.
pub fn unregister_isolate_sink(isolate: *mut c_void) {
    remove(isolate as usize);
}

/// Calls `hook` each time a task is queued for `isolate`'s [`pump_platform`](crate::pump_platform),
/// delayed ones included, and at once if some already are. It replaces an earlier hook, and goes
/// with the isolate; set it after [`track_isolate`]. An isolate with a sink has no queue, so its
/// hook is never called.
///
/// It is called from any thread, V8's background threads and ones inside V8 among them, so it
/// must only wake the isolate's thread: it must not call V8 or block on that thread.
pub fn set_task_hook(isolate: *mut c_void, hook: impl Fn() + Send + Sync + 'static) {
    let slot = slot_of(isolate as usize, true).expect("created");
    if slot.dead.load(Ordering::Acquire) {
        return;
    }
    let hook: TaskHook = Arc::new(hook);
    let waiting = {
        // A post holds this lock while it queues, so it either sees the hook or is counted here.
        let _queue = locked(&slot.queue);
        *write(&slot.hook) = Some(hook.clone());
        slot.pending.load(Ordering::Acquire) > 0
    };
    if waiting {
        hook();
    }
}

/// When [`pump_platform`](crate::pump_platform) next has a task to run for `isolate`: now or
/// earlier for one that is ready, later for a delayed one, `None` with nothing queued.
pub fn next_task_due(isolate: *mut c_void) -> Option<Instant> {
    let slot = slot_of(isolate as usize, false)?;
    if slot.pending.load(Ordering::Acquire) == 0 {
        return None;
    }
    locked(&slot.queue).next_due(Instant::now())
}

/// Drops the tasks queued for `isolate`. [`track_isolate`] does this when the isolate is
/// disposed; call it directly for an isolate that was not tracked.
pub fn forget_isolate(isolate: &v8::Isolate) {
    remove(v8::coroutine_local::isolate_ptr(isolate) as usize);
}

/// Ends the isolate's slot when the isolate is disposed.
struct Tracker(usize);

impl Drop for Tracker {
    fn drop(&mut self) {
        remove(self.0);
    }
}

/// Drops the tasks queued for `isolate` when it is disposed, so the platform keeps nothing for an
/// isolate that is gone, and a later isolate at the same address starts with none of its tasks.
/// Call it once, right after the isolate is created.
pub fn track_isolate(isolate: &mut v8::Isolate) {
    let key = v8::coroutine_local::isolate_ptr(isolate) as usize;
    remove(key);
    revive(key);
    isolate.set_slot(Tracker(key));
}

/// How many isolates the platform holds tasks or a sink for.
#[doc(hidden)]
pub fn tracked_isolates() -> usize {
    read(&SLOTS).values().filter(|slot| !slot.dead.load(Ordering::Acquire)).count()
}

/// Runs the queued foreground tasks of `isolate` until none is ready.
pub(crate) fn pump(isolate: &v8::Isolate) {
    let key = v8::coroutine_local::isolate_ptr(isolate) as usize;
    let cached = LAST.with(|last| {
        last.borrow()
            .as_ref()
            .filter(|(at, slot)| *at == key && !slot.dead.load(Ordering::Acquire))
            .map(|(_, slot)| slot.clone())
    });
    let Some(slot) = cached.or_else(|| {
        let slot = slot_of(key, false).filter(|slot| !slot.dead.load(Ordering::Acquire))?;
        LAST.with(|last| *last.borrow_mut() = Some((key, slot.clone())));
        Some(slot)
    }) else {
        return;
    };
    while slot.pending.load(Ordering::Acquire) > 0 {
        let Some(task) = locked(&slot.queue).pop(Instant::now()) else {
            return;
        };
        slot.pending.fetch_sub(1, Ordering::AcqRel);
        task.run();
    }
}

fn post(isolate: *mut c_void, task: v8::Task, delay: f64, non_nestable: bool) {
    let slot = slot_of(isolate as usize, true).expect("created");
    // A gone isolate's task is dropped: nothing would run it.
    if slot.dead.load(Ordering::Acquire) {
        return;
    }
    let mut queue = locked(&slot.queue);
    let sink = read(&slot.sink).clone();
    if let Some(sink) = sink {
        drop(queue);
        sink.post(task, delay, non_nestable);
        return;
    }
    queue.push(task, delay, Instant::now());
    slot.pending.fetch_add(1, Ordering::AcqRel);
    let hook = read(&slot.hook).clone();
    drop(queue);
    if let Some(hook) = hook {
        hook();
    }
}

/// The platform `init` starts: a default platform whose foreground tasks come here.
pub(crate) struct Router;

impl v8::PlatformImpl for Router {
    fn post_task(&self, isolate: *mut c_void, task: v8::Task) {
        post(isolate, task, 0.0, false);
    }

    fn post_non_nestable_task(&self, isolate: *mut c_void, task: v8::Task) {
        post(isolate, task, 0.0, true);
    }

    fn post_delayed_task(&self, isolate: *mut c_void, task: v8::Task, delay_in_seconds: f64) {
        post(isolate, task, delay_in_seconds, false);
    }

    fn post_non_nestable_delayed_task(&self, isolate: *mut c_void, task: v8::Task, delay_in_seconds: f64) {
        post(isolate, task, delay_in_seconds, true);
    }

    // V8 asks for a new isolate's task runner while setting it up, before it posts a task: an
    // isolate made where a gone one was must not inherit the tombstone, or its tasks are dropped.
    fn isolate_created(&self, isolate: *mut c_void) {
        revive(isolate as usize);
    }

    // The platform is made without idle task support, so V8 never posts one.
    fn post_idle_task(&self, _isolate: *mut c_void, _task: v8::IdleTask) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_tasks_run_in_posting_order_and_delayed_ones_when_due() {
        let start = Instant::now();
        let mut queue = Queue::default();
        queue.push("late", 5.0, start);
        queue.push("a", 0.0, start);
        queue.push("soon", 1.0, start);
        queue.push("b", 0.0, start);

        assert_eq!(queue.pop(start), Some("a"));
        assert_eq!(queue.pop(start), Some("b"));
        assert_eq!(queue.pop(start), None);
        assert_eq!(queue.pop(start + Duration::from_secs(2)), Some("soon"));
        assert_eq!(queue.pop(start + Duration::from_secs(2)), None);
        assert_eq!(queue.pop(start + Duration::from_secs(6)), Some("late"));
    }

    #[test]
    fn equal_due_times_keep_posting_order() {
        let start = Instant::now();
        let mut queue = Queue::default();
        queue.push(1, 1.0, start);
        queue.push(2, 1.0, start);

        assert_eq!(queue.pop(start + Duration::from_secs(2)), Some(1));
        assert_eq!(queue.pop(start + Duration::from_secs(2)), Some(2));
    }

    #[test]
    fn a_negative_or_nan_delay_is_ready_now() {
        let start = Instant::now();
        let mut queue = Queue::default();
        queue.push(1, f64::NAN, start);
        queue.push(2, -3.0, start);

        assert_eq!(queue.pop(start), Some(1));
        assert_eq!(queue.pop(start), Some(2));
    }

    #[test]
    fn a_removed_isolate_leaves_a_tombstone_until_one_is_made_there_again() {
        let key = 0x7000_0000_usize;
        let live = revive(key);
        assert!(!live.dead.load(Ordering::Acquire));

        remove(key);
        // A post that finds the key sees a dead slot and drops its task.
        assert!(slot_of(key, true).unwrap().dead.load(Ordering::Acquire));
        assert!(live.dead.load(Ordering::Acquire));

        let again = revive(key);
        assert!(!again.dead.load(Ordering::Acquire));
        assert!(!Arc::ptr_eq(&live, &again));
        remove(key);
    }
}
