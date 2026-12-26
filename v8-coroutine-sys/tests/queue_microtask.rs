//! Layer 1: `queue_microtask_function` is V8's `queueMicrotask` builtin, and survives a snapshot.

use std::sync::{Mutex, MutexGuard, PoisonError};

use v8_coroutine_sys as v8;
use v8_coroutine_sys::coroutine_local::queue_microtask_function;

fn run<'s>(scope: &mut v8::PinScope<'s, '_>, code: &str) -> v8::Local<'s, v8::Value> {
    let code = v8::String::new(scope, code).unwrap();
    v8::Script::compile(scope, code, None).unwrap().run(scope).unwrap()
}

/// V8 initializes once per process; the tests of this file share it.
/// Each holds the returned lock while it runs, as V8 does not allow a snapshot creator while other
/// threads create isolates.
fn init() -> MutexGuard<'static, ()> {
    static INIT: std::sync::Once = std::sync::Once::new();
    static LOCK: Mutex<()> = Mutex::new(());
    INIT.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn install(scope: &mut v8::PinScope) {
    let function = queue_microtask_function(scope).unwrap();
    let name = v8::String::new(scope, "queue").unwrap();
    scope.get_current_context().global(scope).set(scope, name.into(), function.into());
}

/// Runs jobs through the installed function between two Promise jobs, then a bad argument.
fn check(scope: &mut v8::PinScope) {
    run(
        scope,
        "globalThis.log = [];
         Promise.resolve().then(() => log.push('a'));
         queue(() => log.push('b'));
         queue(new Proxy(() => log.push('c'), {}));
         Promise.resolve().then(() => log.push('d'));
         try { queue(1) } catch (error) { log.push(error.name) }",
    );
    scope.perform_microtask_checkpoint();
    assert_eq!(run(scope, "log.join()").to_rust_string_lossy(scope), "TypeError,a,b,c,d");
}

#[test]
fn jobs_run_in_the_order_of_promise_jobs() {
    let _lock = init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    install(scope);
    check(scope);
}

#[test]
fn a_snapshot_keeps_the_function() {
    let _lock = init();
    let mut creator = v8::Isolate::snapshot_creator(None, None);
    {
        v8::scope!(let scope, &mut creator);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        install(scope);
        scope.set_default_context(context);
    }
    let blob = creator.create_blob(v8::FunctionCodeHandling::Clear).unwrap();

    let isolate = &mut v8::Isolate::new(v8::CreateParams::default().snapshot_blob(blob));
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    check(scope);
}

/// Optimised code calls the builtin directly, which V8 allows only for an enabled one.
#[test]
fn a_hot_caller_runs_optimised() {
    let _lock = init();
    let isolate = &mut v8::Isolate::new(Default::default());
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);
    install(scope);
    run(
        scope,
        "globalThis.n = 1000000;
         const step = () => { if (--n > 0) queue(step); };
         queue(step);",
    );
    scope.perform_microtask_checkpoint();
    assert_eq!(run(scope, "String(n)").to_rust_string_lossy(scope), "0");
}
