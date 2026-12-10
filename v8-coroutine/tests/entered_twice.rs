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
