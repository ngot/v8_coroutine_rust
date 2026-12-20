//! rusty_v8 counts the scopes open on a thread, and which isolate owns them, in a thread local
//! (`scope_owner`). A coroutine switch changes which scopes are open on the thread, so
//! `Coroutine::resume` puts the leaving coroutine's count away and the entering one's back.
//! The debug assertions of rusty_v8 are the check, so run these in a debug build
//! (`cargo test -p v8-coroutine --test scope_owner`).

mod common;
use common::{Js, finish, start};

/// A coroutine inside `allow_scopes_of_another_isolate` that suspends, with a second coroutine
/// holding scopes open across its own suspend: the first one's restore must not see, or throw
/// away, the second one's count.
#[test]
fn nested_suspend_of_the_scope_owner_keeps_each_coroutines_count() {
    common::init("");
    let js = Js::new();
    let mut a = js.coroutine_with(|scope| {
        // SAFETY: the closure opens no scope and uses no handle.
        unsafe {
            v8::allow_scopes_of_another_isolate(|| {
                let _: String = v8_coroutine::suspend();
            })
        };
        Some(v8::Integer::new(scope, 1).into())
    });
    let mut b = js.coroutine("suspend(); String(2)");
    start(&mut a);
    start(&mut b);
    // A resumes, leaves the closure and restores its count while B still has scopes open.
    assert_eq!(finish(&mut a, ""), Ok("1".into()));
    assert_eq!(finish(&mut b, ""), Ok("2".into()));
    // Every count is back to zero: a new coroutine works, and so does one more round.
    let mut c = js.coroutine("String(3)");
    assert_eq!(c.resume(String::new()), Some(Ok("3".into())));
}

/// A coroutine that is never finished keeps its scopes open. They belong to it, so another
/// isolate can be used on the same thread afterwards.
#[test]
fn a_leaked_coroutine_does_not_own_the_thread() {
    common::init("");
    let first = Js::new();
    let mut leaked = first.coroutine("suspend(); String(1)");
    start(&mut leaked);
    std::mem::forget(leaked);
    std::mem::forget(first);
    let second = Js::new();
    let mut b = second.coroutine("String(2)");
    assert_eq!(b.resume(String::new()), Some(Ok("2".into())));
}
