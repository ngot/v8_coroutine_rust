//! A coroutine suspends with the isolate entered more than once, as a foreign embedder leaves it
//! when it enters the isolate again around a call into JS: the extra entries are exited for the
//! unlock and entered again on resume, and another coroutine runs meanwhile.

mod common;

use common::{Js, current_isolate};
use v8_coroutine::Coroutine;

unsafe extern "C" {
    fn v8__Isolate__Enter(isolate: *mut std::ffi::c_void);
    fn v8__Isolate__Exit(isolate: *mut std::ffi::c_void);
}

#[test]
fn suspends_with_the_isolate_entered_twice() {
    common::init("");
    let js = Js::new();
    let mut a = Coroutine::new(js.stack(), js.isolate.clone(), |_, ()| {
        let isolate = current_isolate();
        assert!(!isolate.is_null());
        unsafe { v8__Isolate__Enter(isolate) };
        unsafe { v8__Isolate__Enter(isolate) };
        v8_coroutine::suspend::<()>();
        // Back on resume with all three entries restored.
        assert_eq!(current_isolate(), isolate);
        unsafe { v8__Isolate__Exit(isolate) };
        unsafe { v8__Isolate__Exit(isolate) };
        assert_eq!(current_isolate(), isolate);
        1u32
    });
    let mut b = Coroutine::new(js.stack(), js.isolate.clone(), |_, ()| {
        v8_coroutine::suspend::<()>();
        2u32
    });
    assert!(a.resume(()).is_none());
    // Another coroutine runs while `a` is suspended.
    assert!(b.resume(()).is_none());
    assert_eq!(b.resume(()), Some(2));
    assert_eq!(a.resume(()), Some(1));
}

#[test]
fn another_coroutine_runs_js_while_the_first_waits_entered_twice() {
    common::init("");
    let js = Js::new();
    let mut a = js.coroutine_with(|scope| {
        let isolate = current_isolate();
        unsafe { v8__Isolate__Enter(isolate) };
        unsafe { v8__Isolate__Enter(isolate) };
        v8_coroutine::suspend::<String>();
        unsafe { v8__Isolate__Exit(isolate) };
        unsafe { v8__Isolate__Exit(isolate) };
        assert_eq!(current_isolate(), isolate);
        common::run(scope, "'a done'")
    });
    let mut b = js.coroutine("[1, 2, 3].map((n) => n * 2).join()");

    common::start(&mut a);
    // While `a` waits with the foreign entries exited, `b` runs JS on the thread.
    assert_eq!(common::finish(&mut b, ""), Ok("2,4,6".into()));
    assert_eq!(common::finish(&mut a, ""), Ok("a done".into()));
    // Every entry is balanced: nothing stays entered once both are done.
    assert!(current_isolate().is_null());
}
