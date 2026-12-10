//! The platform keeps nothing for an isolate that was disposed, however many come and go, and a
//! new isolate never runs a task V8 posted for an earlier one at the same address.
//!
//! One test in its own process, so the count of isolates the platform holds is exact.

mod common;

use v8_coroutine::{pump_platform, track_isolate, tracked_isolates};

/// Makes the isolate collect garbage with a `FinalizationRegistry` cleanup pending, so V8 posts a
/// task for it.
fn post_a_cleanup(isolate: &mut v8::Isolate) -> v8::Global<v8::Context> {
    let scope = std::pin::pin!(v8::HandleScope::new(isolate));
    let scope = &mut scope.init();
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    let code = v8::String::new(
        scope,
        "globalThis.registry = new FinalizationRegistry(() => {});
         (() => { registry.register({}, 1); })();",
    )
    .unwrap();

    v8::Script::compile(scope, code, None).unwrap().run(scope).unwrap();

    v8::Global::new(scope, context)
}

#[test]
fn isolates_created_and_disposed_in_a_loop_leave_nothing_behind() {
    common::init("");
    assert_eq!(tracked_isolates(), 0);

    for round in 0..200 {
        let mut isolate = v8::Isolate::new(Default::default());
        track_isolate(&mut isolate);
        // Kept alive, or the registry goes with its context and nothing is posted.
        let context = post_a_cleanup(&mut isolate);
        isolate.low_memory_notification();

        assert_eq!(tracked_isolates(), 1, "round {round}: V8 posted no task");

        // Half the isolates are pumped, half are disposed with their task still queued.
        if round % 2 == 0 {
            pump_platform(&isolate);
        }
        drop(context);
        drop(isolate);

        assert!(tracked_isolates() <= 1, "round {round}: {} isolates held", tracked_isolates());
    }

    assert_eq!(tracked_isolates(), 0);
}
