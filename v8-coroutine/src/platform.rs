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
//! Background (worker thread) tasks and jobs are not touched: the default platform runs them.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard};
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

    /// The next task to run at `now`: a ready one first, else the earliest delayed one that is due.
    pub(crate) fn pop(&mut self, now: Instant) -> Option<T> {
        if let Some(task) = self.ready.pop_front() {
            return Some(task);
        }
        let due = *self.delayed.keys().next().filter(|(at, _)| *at <= now)?;
        self.delayed.remove(&due)
    }
}

#[derive(Default)]
struct State {
    sinks: HashMap<usize, Arc<dyn IsolateTaskSink>>,
    queues: HashMap<usize, Queue<v8::Task>>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<State>> {
    // A panic never happens while the lock is held, so poisoning means nothing here.
    let mut guard = STATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get_or_insert_with(State::default);
    guard
}

/// Sends `isolate`'s foreground tasks to `sink` from now on. Returns false, changing nothing, when
/// the isolate already has a sink. Register before the isolate runs any script, and
/// [`unregister_isolate_sink`] before it is disposed.
pub fn register_isolate_sink(isolate: *mut c_void, sink: Arc<dyn IsolateTaskSink>) -> bool {
    let mut guard = state();
    let state = guard.as_mut().expect("state is made by state()");
    let key = isolate as usize;
    if state.sinks.contains_key(&key) {
        return false;
    }
    let waiting = state.queues.remove(&key);
    state.sinks.insert(key, sink.clone());
    drop(guard);
    // What V8 posted before the registration is the sink's now.
    if let Some(mut queue) = waiting {
        let now = Instant::now();
        while let Some(task) = queue.pop(now) {
            sink.post(task, 0.0, false);
        }
        for ((at, _), task) in std::mem::take(&mut queue.delayed) {
            sink.post(task, at.saturating_duration_since(now).as_secs_f64(), false);
        }
    }
    true
}

/// Stops sending `isolate`'s tasks to its sink and drops what was queued for it.
pub fn unregister_isolate_sink(isolate: *mut c_void) {
    let mut guard = state();
    let state = guard.as_mut().expect("state is made by state()");
    let key = isolate as usize;
    let sink = state.sinks.remove(&key);
    let queue = state.queues.remove(&key);
    drop(guard);
    drop((sink, queue));
}

/// Drops the tasks queued for `isolate`; call it when an isolate [`pump_platform`](crate::pump_platform)
/// served is disposed.
pub fn forget_isolate(isolate: &v8::Isolate) {
    let key = v8::coroutine_local::isolate_ptr(isolate) as usize;
    let queue = state().as_mut().and_then(|state| state.queues.remove(&key));
    drop(queue);
}

/// Runs the queued foreground tasks of `isolate` until none is ready.
pub(crate) fn pump(isolate: &v8::Isolate) {
    let key = v8::coroutine_local::isolate_ptr(isolate) as usize;
    loop {
        let task = {
            let mut guard = state();
            let state = guard.as_mut().expect("state is made by state()");
            state.queues.get_mut(&key).and_then(|queue| queue.pop(Instant::now()))
        };
        match task {
            Some(task) => task.run(),
            None => return,
        }
    }
}

fn post(isolate: *mut c_void, task: v8::Task, delay: f64, non_nestable: bool) {
    let key = isolate as usize;
    let sink = {
        let mut guard = state();
        let state = guard.as_mut().expect("state is made by state()");
        match state.sinks.get(&key) {
            Some(sink) => sink.clone(),
            None => {
                state.queues.entry(key).or_default().push(task, delay, Instant::now());
                return;
            }
        }
    };
    sink.post(task, delay, non_nestable);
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
}
