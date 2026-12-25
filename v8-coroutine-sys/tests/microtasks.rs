//! Layer 1: the microtask exports move one job at a time and carry its owner.

use v8_coroutine_sys as v8;
use v8_coroutine_sys::coroutine_local::*;

fn run<'s>(scope: &mut v8::PinScope<'s, '_>, code: &str) -> v8::Local<'s, v8::Value> {
    let code = v8::String::new(scope, code).unwrap();
    v8::Script::compile(scope, code, None).unwrap().run(scope).unwrap()
}

/// V8 initializes once per process; the tests of this file share it.
fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::set_flags_from_string("--allow-natives-syntax --expose-gc");
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

#[test]
fn jobs_move_one_at_a_time_with_their_owner() {
    init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    let raw = isolate_ptr(isolate);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    run(scope, "globalThis.log = []");
    unsafe { v8_coroutine_microtask_owner(raw, 7) };
    run(scope, "Promise.resolve().then(() => log.push('a'))");
    unsafe { v8_coroutine_microtask_owner(raw, 0) };
    run(scope, "Promise.resolve().then(() => log.push('b'))");
    assert_eq!(unsafe { v8_coroutine_microtask_count(raw) }, 2);
    assert_eq!(unsafe { v8_coroutine_microtask_peek(raw) }, 7);

    let queue = v8::MicrotaskQueue::new(scope, v8::MicrotasksPolicy::Explicit);
    let mut owner = -1;
    assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 1);
    assert_eq!(owner, 7);
    // A queue holding a job takes no other.
    assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, -1);
    queue.perform_checkpoint(scope);
    assert_eq!(run(scope, "log.join()").to_rust_string_lossy(scope), "a");

    assert_eq!(unsafe { v8_coroutine_microtask_peek(raw) }, 0);
    assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 1);
    assert_eq!(owner, 0);
    queue.perform_checkpoint(scope);
    assert_eq!(run(scope, "log.join()").to_rust_string_lossy(scope), "a,b");
    assert_eq!(unsafe { v8_coroutine_microtask_count(raw) }, 0);
    assert_eq!(unsafe { v8_coroutine_microtask_peek(raw) }, -1);
    assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 0);
}

/// A job captures whatever the isolate's continuation preserved embedder data holds: `peek` and
/// `take` report 0 for an object, and `microtask_data` returns the object itself, from the default
/// queue and from the queue a job moved to.
#[test]
fn an_object_owner_comes_back_as_a_value() {
    init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    let raw = isolate_ptr(isolate);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    run(scope, "globalThis.log = []; globalThis.frame = { tag: 'frame' }");
    assert!(microtask_data(scope, None).is_none());

    let frame = run(scope, "frame");
    scope.set_continuation_preserved_embedder_data(frame);
    run(scope, "Promise.resolve().then(() => log.push(typeof frame))");
    scope.set_continuation_preserved_embedder_data(v8::undefined(scope).into());
    run(scope, "Promise.resolve().then(() => log.push('plain'))");

    // A plain object names no owner.
    assert_eq!(unsafe { v8_coroutine_microtask_peek(raw) }, 0);
    let data = microtask_data(scope, None).unwrap();
    assert!(data.strict_equals(frame));

    let queue = v8::MicrotaskQueue::new(scope, v8::MicrotasksPolicy::Explicit);
    let mut owner = -1;
    assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 2);
    assert_eq!(owner, 0);
    assert!(microtask_data(scope, Some(&queue)).unwrap().strict_equals(frame));
    queue.perform_checkpoint(scope);
    assert!(microtask_data(scope, Some(&queue)).is_none());

    // The second job captured undefined.
    assert!(microtask_data(scope, None).unwrap().is_undefined());
    assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 1);
    queue.perform_checkpoint(scope);
    assert_eq!(run(scope, "log.join()").to_rust_string_lossy(scope), "object,plain");
}

/// An object with embedder fields names the job's owner in field 0, so `peek` and `take` route by
/// it, and `microtask_data` still returns the object with whatever else it holds in field 1.
#[test]
fn a_carrier_routes_by_its_base_field() {
    init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    let raw = isolate_ptr(isolate);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    run(scope, "globalThis.log = []");
    let template = v8::ObjectTemplate::new(scope);
    template.set_internal_field_count(2);
    let carrier = template.new_instance(scope).unwrap();
    let base = v8::Integer::new(scope, 41);
    let frame = v8::Object::new(scope);
    assert!(carrier.set_internal_field(0, base.into()));
    assert!(carrier.set_internal_field(1, frame.into()));
    // Set from a persistent handle, as an embedder does with no scope at hand.
    let held = v8::Global::new(scope, carrier);
    unsafe { v8_coroutine_microtask_owner_slot(raw, global_slot(&held)) };
    run(scope, "Promise.resolve().then(() => log.push('carried'))");
    unsafe { v8_coroutine_microtask_owner(raw, 0) };

    assert_eq!(unsafe { v8_coroutine_microtask_peek(raw) }, 41);
    assert!(microtask_data(scope, None).unwrap().strict_equals(carrier.into()));
    let queue = v8::MicrotaskQueue::new(scope, v8::MicrotasksPolicy::Explicit);
    let mut owner = -1;
    // 2: the job's data is an object.
    assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 2);
    assert_eq!(owner, 41);
    assert!(microtask_data(scope, Some(&queue)).unwrap().strict_equals(carrier.into()));
    queue.perform_checkpoint(scope);
    assert_eq!(run(scope, "log.join()").to_rust_string_lossy(scope), "carried");
}

/// A job remembers the turn that was current when it was queued, through the ring's growth and
/// across `take`, whatever its owner is.
#[test]
fn a_job_remembers_the_turn_that_queued_it() {
    init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    let raw = isolate_ptr(isolate);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    run(scope, "globalThis.log = []");
    assert_eq!(unsafe { v8_coroutine_microtask_peek_turn(raw) }, -1);
    // Far more jobs than the queue's first capacity, so its ring grows with the turns in it.
    for turn in 1..=100u32 {
        unsafe { v8_coroutine_microtask_turn(raw, turn) };
        run(scope, &format!("Promise.resolve().then(() => log.push({turn}))"));
    }
    unsafe { v8_coroutine_microtask_turn(raw, 0) };
    run(scope, "Promise.resolve().then(() => log.push(0))");

    let queue = v8::MicrotaskQueue::new(scope, v8::MicrotasksPolicy::Explicit);
    let mut owner = -1;
    for turn in 1..=100i64 {
        assert_eq!(unsafe { v8_coroutine_microtask_peek_turn(raw) }, turn);
        assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 1);
        queue.perform_checkpoint(scope);
    }
    assert_eq!(unsafe { v8_coroutine_microtask_peek_turn(raw) }, 0);
    assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 1);
    queue.perform_checkpoint(scope);
    assert_eq!(unsafe { v8_coroutine_microtask_peek_turn(raw) }, -1);
    assert_eq!(run(scope, "log.length").uint32_value(scope).unwrap(), 101);
}

/// Jobs queued from optimized code (`await` and `.then` in a function the optimizing compiler
/// compiled), which enqueue through the builtin rather than the C++ queue, carry the turn too.
#[test]
fn optimized_code_stamps_the_turn() {
    init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    let raw = isolate_ptr(isolate);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    run(
        scope,
        "globalThis.log = [];
         async function work(n) { await null; log.push(n); }
         function chain(n) { Promise.resolve().then(() => log.push(n)); }
         %PrepareFunctionForOptimization(work);
         %PrepareFunctionForOptimization(chain);
         work(0); chain(0);
         %OptimizeFunctionOnNextCall(work);
         %OptimizeFunctionOnNextCall(chain);",
    );
    let queue = v8::MicrotaskQueue::new(scope, v8::MicrotasksPolicy::Explicit);
    let mut owner = -1;
    while unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) } == 1 {
        queue.perform_checkpoint(scope);
    }
    run(scope, "log.length = 0");
    // 100 jobs, more than the first capacity, through the optimized functions.
    for turn in 1..=50u32 {
        unsafe { v8_coroutine_microtask_turn(raw, turn) };
        run(scope, &format!("work({turn}); chain({turn})"));
    }
    unsafe { v8_coroutine_microtask_turn(raw, 0) };
    let mut seen = Vec::new();
    loop {
        let turn = unsafe { v8_coroutine_microtask_peek_turn(raw) };
        if turn < 0 {
            break;
        }
        seen.push(turn);
        assert_eq!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) }, 1);
        queue.perform_checkpoint(scope);
    }
    // `work` queues its continuation after `await null` and `chain` one job: each turn twice.
    let expected: Vec<i64> = (1..=50).flat_map(|turn| [turn, turn]).collect();
    assert_eq!(seen, expected);
}

/// An async generator's `yield` queues a job too: it carries the owner of the code that resumed
/// the generator, so a coroutine that waits for the value can run it itself.
#[test]
fn an_async_generator_yield_keeps_the_owner() {
    init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    let raw = isolate_ptr(isolate);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    unsafe { v8_coroutine_microtask_owner(raw, 7) };
    run(scope, "(async function* () { yield 1; })().next()");
    unsafe { v8_coroutine_microtask_owner(raw, 0) };
    assert_eq!(unsafe { v8_coroutine_microtask_peek(raw) }, 7);
}

/// Queues `jobs`, moves the first into a queue of its own, opens a batch there and returns what
/// ran in its one checkpoint. The rest of the default queue is run and dropped from the log.
fn batch(jobs: &str, turns: &[u32], max: usize, promise: Option<&str>) -> String {
    init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    let raw = isolate_ptr(isolate);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    let stop =
        v8::Function::new(scope, |scope: &mut v8::PinScope, _: v8::FunctionCallbackArguments, _: v8::ReturnValue| {
            unsafe { v8_coroutine_microtask_stop(isolate_ptr(scope)) };
        })
        .unwrap();
    let name = v8::String::new(scope, "stop").unwrap();
    context.global(scope).set(scope, name.into(), stop.into());
    let terminate =
        v8::Function::new(scope, |scope: &mut v8::PinScope, _: v8::FunctionCallbackArguments, _: v8::ReturnValue| {
            scope.terminate_execution();
        })
        .unwrap();
    let name = v8::String::new(scope, "terminate").unwrap();
    context.global(scope).set(scope, name.into(), terminate.into());
    // `data(n)`: the jobs queued from now on carry `n`.
    let data = v8::Function::new(
        scope,
        |scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, _: v8::ReturnValue| {
            scope.set_continuation_preserved_embedder_data(args.get(0));
        },
    )
    .unwrap();
    let name = v8::String::new(scope, "data").unwrap();
    context.global(scope).set(scope, name.into(), data.into());
    run(scope, "globalThis.log = []; globalThis.job = (x) => Promise.resolve().then(x)");
    let settled = run(scope, "globalThis.done = Promise.withResolvers(); done.promise");
    // One job per line, each queued in its turn.
    for (line, &turn) in jobs.lines().zip(turns.iter().cycle()) {
        unsafe { v8_coroutine_microtask_turn(raw, turn) };
        run(scope, line);
    }
    let queue = v8::MicrotaskQueue::new(scope, v8::MicrotasksPolicy::Explicit);
    let mut owner = -1;
    assert!(unsafe { v8_coroutine_microtask_take(raw, queue_ptr(&queue), &mut owner) } > 0);
    let promise = promise.map(|_| v8::Local::<v8::Promise>::try_from(settled).unwrap());
    microtask_checkpoint_batch(scope, &queue, turns[0], max, promise);
    scope.cancel_terminate_execution();
    let ran = run(scope, "log.join('')").to_rust_string_lossy(scope);
    // Whatever the batch left is still in the default queue, in order.
    scope.perform_microtask_checkpoint();
    let all = run(scope, "log.join('')").to_rust_string_lossy(scope);
    assert!(all.starts_with(&ran), "{all} lost the order of {ran}");
    ran
}

const THREE: &str = "job(() => log.push('a'))\njob(() => log.push('b'))\njob(() => log.push('c'))";

#[test]
fn a_batch_takes_the_next_jobs_up_to_max() {
    assert_eq!(batch(THREE, &[1], 8, None), "abc");
    assert_eq!(batch(THREE, &[1], 1, None), "ab");
    assert_eq!(batch(THREE, &[1], 0, None), "a");
}

#[test]
fn a_batch_ends_at_another_turn() {
    assert_eq!(batch(THREE, &[1, 1, 2], 8, None), "ab");
}

#[test]
fn a_batch_ends_at_other_continuation_data() {
    let job = |(name, data): (&str, u32)| format!("data({data}); job(() => log.push('{name}'))");
    let jobs = [("a", 1), ("b", 1), ("c", 2)].map(job).join("\n");
    assert_eq!(batch(&jobs, &[1], 8, None), "ab");
}

#[test]
fn a_batch_ends_when_a_job_stops_it() {
    let jobs = "job(() => log.push('a'))\njob(() => { stop(); log.push('b') })\njob(() => log.push('c'))";
    assert_eq!(batch(jobs, &[1], 8, None), "ab");
}

/// A terminating isolate takes no job out of the default queue: it is still there to run once the
/// termination is cancelled.
#[test]
fn a_batch_ends_when_execution_is_terminating() {
    let jobs = "job(() => log.push('a'))\njob(() => { log.push('b'); terminate() })\njob(() => log.push('c'))";
    assert_eq!(batch(jobs, &[1], 8, None), "ab");
}

#[test]
fn a_batch_ends_when_the_promise_settles() {
    let jobs = "job(() => log.push('a'))\njob(() => { done.resolve(); log.push('b') })\njob(() => log.push('c'))";
    assert_eq!(batch(jobs, &[1], 8, Some("done")), "ab");
    assert_eq!(batch(jobs, &[1], 8, None), "abc");
}

/// A batch's continuation data and promise are GC roots while it runs, and a batched job sees the
/// data it was queued with.
#[test]
fn a_batch_survives_a_collection() {
    let jobs = "job(() => { gc(); log.push('a') })\njob(() => { gc(); log.push('b') })\njob(() => log.push('c'))";
    assert_eq!(batch(jobs, &[1], 8, Some("done")), "abc");
}
