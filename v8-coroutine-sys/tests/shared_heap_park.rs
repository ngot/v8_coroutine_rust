//! Layer 1: a shared GC does not wait for an isolate whose thread is idle outside V8 once that
//! isolate's main-thread heap is parked.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use v8_coroutine_sys as v8;
use v8_coroutine_sys::coroutine_local::*;

fn run<'s>(scope: &mut v8::PinScope<'s, '_>, code: &str) -> v8::Local<'s, v8::Value> {
    let code = v8::String::new(scope, code).unwrap();
    v8::Script::compile(scope, code, None).unwrap().run(scope).unwrap()
}

/// The first isolate is the shared space isolate and is destroyed last; this test owns it.
#[test]
fn a_parked_idle_isolate_does_not_stall_a_shared_gc() {
    let platform = v8::new_default_platform(0, false).make_shared();
    v8::V8::set_flags_from_string("--harmony-struct");
    v8::V8::initialize_platform(platform);
    v8::V8::initialize();
    let isolate = &mut v8::Isolate::new(Default::default());
    assert!(has_shared_space(isolate));
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);

    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let idle = std::thread::spawn(move || {
        let isolate = &mut v8::Isolate::new(Default::default());
        assert!(has_shared_space(isolate));
        // The thread idles outside V8, as an event loop does between events.
        unsafe { heap_park(isolate) };
        ready_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        unsafe { heap_unpark(isolate) };
    });
    ready_rx.recv().unwrap();

    let started = Instant::now();
    run(
        scope,
        "let keep = []; for (let i = 0; i < 120; i++) { keep.push(new SharedArray(1 << 20)); if (keep.length > 3) keep.shift(); }",
    );
    assert!(started.elapsed() < Duration::from_secs(20), "the allocations took {:?}", started.elapsed());
    release_tx.send(()).unwrap();
    idle.join().unwrap();
}
