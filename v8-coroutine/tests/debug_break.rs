//! Layer 2 for the debugger: a pause requested of an idle program is requested of the isolate, so
//! it stops whichever coroutine calls a function next. Stock V8 keeps the break-on-next-call flag
//! in the thread state it archives, and the next thread starts without it: the pause never came.

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use common::{Js, finish, start};
use v8::inspector::{
    Channel, ChannelImpl, StringBuffer, StringView, V8Inspector, V8InspectorClient, V8InspectorClientImpl,
    V8InspectorClientTrustLevel, V8InspectorSession,
};

struct Pauses(Rc<Cell<u32>>);

impl V8InspectorClientImpl for Pauses {
    fn run_message_loop_on_pause(&self, _: i32) {
        self.0.set(self.0.get() + 1);
    }
}

struct Quiet;

impl ChannelImpl for Quiet {
    fn send_response(&self, _: i32, _: v8::UniquePtr<StringBuffer>) {}

    fn send_notification(&self, _: v8::UniquePtr<StringBuffer>) {}

    fn flush_protocol_notifications(&self) {}
}

fn post(session: &V8InspectorSession, message: &str) {
    let units: Vec<u16> = message.encode_utf16().collect();
    session.dispatch_protocol_message(StringView::from(&units[..]));
}

struct Debugger {
    pauses: Rc<Cell<u32>>,
    // Dropped in this order: the session before the inspector.
    session: RefCell<Option<V8InspectorSession>>,
    inspector: V8Inspector,
}

impl Debugger {
    fn new(js: &Js) -> Self {
        let pauses = Rc::new(Cell::new(0));
        let mut locker = js.isolate.lock();
        v8::scope!(let scope, &mut *locker);
        let context = v8::Local::new(scope, &*js.context);
        let scope = &mut v8::ContextScope::new(scope, context);
        let inspector = V8Inspector::create(scope, V8InspectorClient::new(Box::new(Pauses(pauses.clone()))));
        inspector.context_created(context, 1, StringView::from(&b"test"[..]), StringView::empty());
        let session = inspector.connect(
            1,
            Channel::new(Box::new(Quiet)),
            StringView::empty(),
            V8InspectorClientTrustLevel::FullyTrusted,
        );
        post(&session, r#"{"id":1,"method":"Debugger.enable"}"#);
        Debugger { pauses, session: RefCell::new(Some(session)), inspector }
    }

    /// `Debugger.pause` with no JavaScript on the stack, as an idle program gets it.
    fn pause(&self, js: &Js) {
        let mut locker = js.isolate.lock();
        v8::scope!(let scope, &mut *locker);
        let context = v8::Local::new(scope, &*js.context);
        let _scope = &mut v8::ContextScope::new(scope, context);
        post(self.session.borrow().as_ref().unwrap(), r#"{"id":2,"method":"Debugger.pause"}"#);
    }
}

impl Drop for Debugger {
    fn drop(&mut self) {
        self.session.borrow_mut().take();
        let _ = &self.inspector;
    }
}

const CALL: &str = "function work() { return 1; } work(); 'ran'";

/// B suspends last, so the request lands in its archived state, which A's resume restores over.
#[test]
fn a_pause_requested_while_idle_stops_the_coroutine_resumed_next() {
    common::init("");
    let js = Js::new();
    let debugger = Debugger::new(&js);
    let mut a = js.coroutine(&format!("suspend(); {CALL}"));
    let mut b = js.coroutine("suspend(); 'B'");
    start(&mut a);
    start(&mut b);
    debugger.pause(&js);
    assert_eq!(finish(&mut a, ""), Ok("ran".into()));
    assert_eq!(debugger.pauses.get(), 1, "the pause stayed with the thread state that was archived");
    assert_eq!(finish(&mut b, ""), Ok("B".into()));
}

/// A coroutine's first entry initialises its debugger state, which must keep a pending pause.
#[test]
fn a_pause_requested_while_idle_stops_a_new_coroutine() {
    common::init("");
    let js = Js::new();
    let debugger = Debugger::new(&js);
    let mut a = js.coroutine("suspend(); 'A'");
    start(&mut a);
    debugger.pause(&js);
    let mut c = js.coroutine(CALL);
    assert_eq!(c.resume(String::new()), Some(Ok("ran".into())));
    assert_eq!(debugger.pauses.get(), 1, "the pause was cleared when C's debugger state started");
    assert_eq!(finish(&mut a, ""), Ok("A".into()));
}

/// The pause is served once: a coroutine that runs after it is not stopped again.
#[test]
fn a_served_pause_does_not_stop_the_next_coroutine() {
    common::init("");
    let js = Js::new();
    let debugger = Debugger::new(&js);
    let mut a = js.coroutine(&format!("suspend(); {CALL}"));
    let mut b = js.coroutine(&format!("suspend(); {CALL}"));
    start(&mut a);
    start(&mut b);
    debugger.pause(&js);
    assert_eq!(finish(&mut a, ""), Ok("ran".into()));
    assert_eq!(finish(&mut b, ""), Ok("ran".into()));
    assert_eq!(debugger.pauses.get(), 1, "the pause came back in the other coroutine");
}

/// A top-level Locker's drop frees the thread's state without archiving it, and the next coroutine
/// starts a fresh one: the pause must survive that too, with no other coroutine involved.
#[test]
fn a_pause_requested_while_idle_survives_the_lockers_drop() {
    common::init("");
    let js = Js::new();
    let debugger = Debugger::new(&js);
    debugger.pause(&js);
    let mut c = js.coroutine(CALL);
    assert_eq!(c.resume(String::new()), Some(Ok("ran".into())));
    assert_eq!(debugger.pauses.get(), 1, "the pause was lost when the Locker that requested it dropped");
}

/// Control for the harness: a `debugger` statement reaches the client, so a missing pause above is
/// the patch, not the setup.
#[test]
fn a_debugger_statement_pauses() {
    common::init("");
    let js = Js::new();
    let debugger = Debugger::new(&js);
    let mut c = js.coroutine("debugger; 1");
    c.resume(String::new());
    assert_eq!(debugger.pauses.get(), 1, "debugger statement");
}
