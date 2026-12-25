//! Foreground tasks V8 posts for an isolate go to the sink registered for it, or else wait for
//! `pump_platform`.

mod common;

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use v8_coroutine::{
    IsolateTaskSink, forget_isolate, next_task_due, pump_platform, register_isolate_sink, set_task_hook,
    unregister_isolate_sink,
};

/// Keeps every task it is given, as an embedder's own scheduler would until its thread runs them.
#[derive(Default)]
struct Collect {
    tasks: Mutex<Vec<v8::Task>>,
}

impl IsolateTaskSink for Collect {
    fn post(&self, task: v8::Task, _delay_in_seconds: f64, _non_nestable: bool) {
        self.tasks.lock().unwrap().push(task);
    }
}

fn eval(scope: &mut v8::PinScope, source: &str) -> String {
    let code = v8::String::new(scope, source).unwrap();
    let script = v8::Script::compile(scope, code, None).unwrap();
    script.run(scope).unwrap().to_rust_string_lossy(scope)
}

/// Registers a `FinalizationRegistry` entry for an object that is then dropped and collected, so
/// that V8 posts the cleanup task to the platform.
fn collect_garbage_with_a_cleanup_pending(isolate: &mut v8::Isolate) -> v8::Global<v8::Context> {
    let scope = std::pin::pin!(v8::HandleScope::new(isolate));
    let scope = &mut scope.init();
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);

    eval(
        scope,
        "globalThis.cleaned = 0;
         globalThis.registry = new FinalizationRegistry(() => { cleaned++; });
         (() => { registry.register({}, 1); })();
         'registered'",
    );
    v8::Global::new(scope, context)
}

fn cleaned(isolate: &mut v8::Isolate, context: &v8::Global<v8::Context>) -> String {
    let scope = std::pin::pin!(v8::HandleScope::new(isolate));
    let scope = &mut scope.init();
    let context = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context);

    eval(scope, "String(cleaned)")
}

fn isolate_ptr(isolate: &v8::Isolate) -> *mut c_void {
    v8::coroutine_local::isolate_ptr(isolate)
}

#[test]
fn a_registered_isolate_gets_its_tasks_in_its_sink() {
    common::init("");
    let mut isolate = v8::Isolate::new(Default::default());
    let sink = Arc::new(Collect::default());

    assert!(register_isolate_sink(isolate_ptr(&isolate), sink.clone()));

    let context = collect_garbage_with_a_cleanup_pending(&mut isolate);

    isolate.low_memory_notification();
    // Nothing runs the cleanup until the sink's owner does.
    pump_platform(&isolate);
    assert_eq!(cleaned(&mut isolate, &context), "0");
    assert!(!sink.tasks.lock().unwrap().is_empty(), "V8 posted a task for the registered isolate");

    let tasks = std::mem::take(&mut *sink.tasks.lock().unwrap());

    for task in tasks {
        task.run();
    }

    assert_eq!(cleaned(&mut isolate, &context), "1");

    unregister_isolate_sink(isolate_ptr(&isolate));
}

#[test]
fn an_unregistered_isolate_keeps_its_tasks_for_pump_platform() {
    common::init("");
    let mut isolate = v8::Isolate::new(Default::default());
    let context = collect_garbage_with_a_cleanup_pending(&mut isolate);

    isolate.low_memory_notification();
    assert_eq!(cleaned(&mut isolate, &context), "0");

    pump_platform(&isolate);

    assert_eq!(cleaned(&mut isolate, &context), "1");

    forget_isolate(&isolate);
}

#[test]
fn a_sink_only_gets_its_own_isolates_tasks() {
    common::init("");
    let registered = v8::Isolate::new(Default::default());
    let mut other = v8::Isolate::new(Default::default());
    let sink = Arc::new(Collect::default());

    assert!(register_isolate_sink(isolate_ptr(&registered), sink.clone()));

    let other_context = collect_garbage_with_a_cleanup_pending(&mut other);

    other.low_memory_notification();

    assert!(sink.tasks.lock().unwrap().is_empty(), "the other isolate's task is not the sink's");

    pump_platform(&other);

    assert_eq!(cleaned(&mut other, &other_context), "1");

    unregister_isolate_sink(isolate_ptr(&registered));
    forget_isolate(&other);
}

#[test]
fn an_isolate_registers_once() {
    common::init("");
    let isolate = v8::Isolate::new(Default::default());
    let key = isolate_ptr(&isolate);

    assert!(register_isolate_sink(key, Arc::new(Collect::default())));
    assert!(!register_isolate_sink(key, Arc::new(Collect::default())));

    unregister_isolate_sink(key);

    assert!(register_isolate_sink(key, Arc::new(Collect::default())));

    unregister_isolate_sink(key);
}

fn count_posts(isolate: &v8::Isolate) -> Arc<AtomicUsize> {
    let posts = Arc::new(AtomicUsize::new(0));
    let counted = posts.clone();
    set_task_hook(isolate_ptr(isolate), move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    posts
}

#[test]
fn a_hook_hears_of_a_queued_task_and_pump_platform_still_runs_it() {
    common::init("");
    let mut isolate = v8::Isolate::new(Default::default());
    let posts = count_posts(&isolate);
    let context = collect_garbage_with_a_cleanup_pending(&mut isolate);

    isolate.low_memory_notification();

    assert!(posts.load(Ordering::SeqCst) > 0);
    assert!(next_task_due(isolate_ptr(&isolate)).is_some_and(|at| at <= Instant::now()));

    pump_platform(&isolate);

    assert_eq!(cleaned(&mut isolate, &context), "1");
    forget_isolate(&isolate);
}

#[test]
fn a_hook_set_after_a_post_is_called_at_once() {
    common::init("");
    let mut isolate = v8::Isolate::new(Default::default());
    let _context = collect_garbage_with_a_cleanup_pending(&mut isolate);

    isolate.low_memory_notification();

    assert_eq!(count_posts(&isolate).load(Ordering::SeqCst), 1);
    forget_isolate(&isolate);
}

/// `Atomics.waitAsync` with a timeout is a delayed task: the hook hears of it, and it is due when
/// the wait times out.
#[test]
fn a_delayed_task_is_announced_with_its_due_time() {
    common::init("");
    let mut isolate = v8::Isolate::new(Default::default());
    let posts = count_posts(&isolate);
    let before = Instant::now();
    {
        let scope = std::pin::pin!(v8::HandleScope::new(&mut isolate));
        let scope = &mut scope.init();
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        eval(scope, "Atomics.waitAsync(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 60000); 'waiting'");
    }

    assert!(posts.load(Ordering::SeqCst) > 0);
    let due = next_task_due(isolate_ptr(&isolate)).expect("a delayed task");
    assert!(due >= before + Duration::from_secs(60) && due <= Instant::now() + Duration::from_secs(60));
    forget_isolate(&isolate);
    assert_eq!(next_task_due(isolate_ptr(&isolate)), None);
}

/// A new isolate made where a forgotten one was gets its tasks, whatever the allocator reuses.
#[test]
fn an_isolate_made_at_a_forgotten_ones_address_keeps_its_tasks_for_pump_platform() {
    common::init("");
    let mut reused = false;

    for _ in 0..200 {
        let first = v8::Isolate::new(Default::default());
        let address = isolate_ptr(&first);
        forget_isolate(&first);
        drop(first);

        let mut second = v8::Isolate::new(Default::default());
        if isolate_ptr(&second) != address {
            continue;
        }
        reused = true;

        let context = collect_garbage_with_a_cleanup_pending(&mut second);

        second.low_memory_notification();
        pump_platform(&second);

        assert_eq!(cleaned(&mut second, &context), "1");
        forget_isolate(&second);
        break;
    }
    assert!(reused, "the allocator never reused an isolate address");
}
