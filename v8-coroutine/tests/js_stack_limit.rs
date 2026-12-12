//! `js_stack_limit` names the running coroutine's own JS limit: an address inside its stack,
//! `STACK_MARGIN` above the low end, and below the stack pointer.

mod common;

use v8_coroutine::{Coroutine, CoroutineStack, STACK_MARGIN, js_stack_limit};

/// A stack pointer inside the calling frame.
#[inline(never)]
fn sp() -> usize {
    let x = 0u8;
    std::hint::black_box(&x) as *const u8 as usize
}

fn coroutine(js: &common::Js) -> Coroutine<(), (usize, usize)> {
    Coroutine::new(CoroutineStack::new(), js.isolate.clone(), |_, ()| {
        let first = js_stack_limit().expect("on a coroutine");
        assert!(first < sp(), "the limit is below the stack pointer");
        v8_coroutine::suspend::<()>();
        (first, js_stack_limit().expect("on a coroutine"))
    })
}

#[test]
fn none_off_a_coroutine() {
    common::init("");
    assert_eq!(js_stack_limit(), None);
}

#[test]
fn each_coroutine_reports_its_own_limit() {
    common::init("");
    let js = common::Js::new();
    let (mut a, mut b) = (coroutine(&js), coroutine(&js));
    assert!(a.resume(()).is_none());
    assert!(b.resume(()).is_none());
    // Resumed out of order: the limit follows the coroutine, not the thread.
    let (b1, b2) = b.resume(()).unwrap();
    let (a1, a2) = a.resume(()).unwrap();
    assert_eq!(a1, a2);
    assert_eq!(b1, b2);
    assert_ne!(a1, b1);
    assert_eq!(js_stack_limit(), None);
}

#[test]
fn the_limit_is_the_stack_bottom_plus_the_margin() {
    common::init("");
    let js = common::Js::new();
    let stack = CoroutineStack::new();
    let size = stack.size();
    let mut c = Coroutine::new(stack, js.isolate.clone(), |_, ()| {
        let limit = js_stack_limit().unwrap();
        (sp(), limit)
    });
    let (at, limit) = c.resume(()).unwrap();
    // The stack's top is above `sp`, so its bottom is within `size` below it.
    assert!(at - limit < size && at - limit > 0, "sp {at:#x}, limit {limit:#x}, size {size}");
    assert!(limit - STACK_MARGIN > at - size, "the margin lies inside the stack");
    // A stack reused after `into_stack` keeps its own limit.
    let stack = c.into_stack();
    let mut again = Coroutine::new(stack, js.isolate.clone(), |_, ()| (sp(), js_stack_limit().unwrap()));
    let (_, again_limit) = again.resume(()).unwrap();
    assert_eq!(again_limit, limit);
}
