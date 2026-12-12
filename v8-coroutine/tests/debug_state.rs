//! V8's `Debug` keeps part of its state per thread, which the coroutine patch archives with each
//! coroutine's thread state. A request of the isolate must not live in it.
//!
//! `Debugger.pause` means "stop at the next call", wherever that is. Armed from a coroutine that
//! ends before it calls anything, the request must still stop the next coroutine that calls.
//! A breakpoint id names one breakpoint of the isolate, whichever coroutine set it.

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use common::{Js, finish, run, start};
use v8::inspector::{
    Channel, ChannelImpl, StringBuffer, StringView, V8Inspector, V8InspectorClient, V8InspectorClientImpl,
    V8InspectorClientTrustLevel, V8InspectorSession,
};

struct Client {
    pauses: Rc<Cell<u32>>,
}

impl V8InspectorClientImpl for Client {
    fn run_message_loop_on_pause(&self, _: i32) {
        self.pauses.set(self.pauses.get() + 1);
    }
}

struct Sink(Rc<RefCell<Vec<String>>>);

fn text(message: v8::UniquePtr<StringBuffer>) -> String {
    let Some(message) = message.as_ref() else {
        return String::new();
    };
    let view = message.string();
    match (view.characters8(), view.characters16()) {
        (Some(bytes), _) => bytes.iter().map(|&b| b as char).collect(),
        (_, Some(units)) => String::from_utf16_lossy(units),
        _ => String::new(),
    }
}

impl ChannelImpl for Sink {
    fn send_response(&self, _: i32, message: v8::UniquePtr<StringBuffer>) {
        self.0.borrow_mut().push(text(message));
    }

    fn send_notification(&self, _: v8::UniquePtr<StringBuffer>) {}

    fn flush_protocol_notifications(&self) {}
}

// The session and the inspector go before the isolate they belong to.
struct Debugger {
    session: Rc<V8InspectorSession>,
    _inspector: V8Inspector,
    pauses: Rc<Cell<u32>>,
    responses: Rc<RefCell<Vec<String>>>,
    js: Js,
}

fn post(session: &V8InspectorSession, message: &str) {
    let units: Vec<u16> = message.encode_utf16().collect();
    session.dispatch_protocol_message(StringView::from(&units[..]));
}

impl Debugger {
    fn new() -> Self {
        common::init("");
        let js = Js::new();
        let pauses = Rc::new(Cell::new(0));
        let responses = Rc::new(RefCell::new(Vec::new()));
        let (inspector, session) = {
            let mut locker = js.isolate.lock();
            v8::scope!(let scope, &mut *locker);
            let context = v8::Local::new(scope, &*js.context);
            let scope = &mut v8::ContextScope::new(scope, context);
            let client = V8InspectorClient::new(Box::new(Client { pauses: pauses.clone() }));
            let inspector = V8Inspector::create(scope, client);
            inspector.context_created(context, 1, StringView::from(&b"test"[..]), StringView::empty());
            let channel = Channel::new(Box::new(Sink(responses.clone())));
            let session = inspector.connect(1, channel, StringView::empty(), V8InspectorClientTrustLevel::FullyTrusted);
            post(&session, r#"{"id":1,"method":"Debugger.enable"}"#);
            (inspector, session)
        };

        Debugger { js, pauses, responses, session: Rc::new(session), _inspector: inspector }
    }
}

/// `Debugger.pause` armed in a coroutine that makes no call after it stops the next call in
/// another coroutine, which is what the frontend asked for.
#[test]
fn a_pause_request_is_isolate_wide() {
    let debugger = Debugger::new();
    let session = debugger.session.clone();
    // Arms the request and ends: no function call follows it on this coroutine.
    let mut arm = debugger.js.coroutine_with(move |scope| {
        post(&session, r#"{"id":2,"method":"Debugger.pause"}"#);
        v8::String::new(scope, "armed").map(Into::into)
    });

    assert_eq!(finish(&mut arm, "").as_deref(), Ok("armed"));
    assert_eq!(debugger.pauses.get(), 0, "nothing ran that could stop");

    let mut calls = debugger.js.coroutine("function f() { return 1; } f()");

    assert_eq!(finish(&mut calls, "").as_deref(), Ok("1"));
    assert_eq!(debugger.pauses.get(), 1, "the next call in another coroutine must pause");
}

/// The pause consumes the request: a coroutine suspended after it stopped does not stop again when
/// it resumes, and no other coroutine stops for it.
#[test]
fn a_pause_request_stops_once() {
    let debugger = Debugger::new();
    let session = debugger.session.clone();
    let mut armed = debugger.js.coroutine_with(move |scope| {
        post(&session, r#"{"id":2,"method":"Debugger.pause"}"#);
        run(scope, "function g() { return suspend(); } g(); function h() { return 2; } h()")
    });

    start(&mut armed);
    assert_eq!(debugger.pauses.get(), 1, "the call after the request stops");

    let mut other = debugger.js.coroutine("function f() { return 1; } f()");

    assert_eq!(finish(&mut other, "").as_deref(), Ok("1"));
    assert_eq!(debugger.pauses.get(), 1, "a spent request stops no other coroutine");
    assert_eq!(finish(&mut armed, "go").as_deref(), Ok("2"));
    assert_eq!(debugger.pauses.get(), 1, "a resumed coroutine does not stop for a spent request");
}

/// Breakpoints set from two coroutines get two ids; removing one leaves the other.
fn breakpoint_ids_are_isolate_wide(remove_first: bool) {
    let debugger = Debugger::new();
    let src = "function a() { return 1; }\nfunction b() { return 2; }\n";
    // The script is compiled with a name, in the first coroutine; each coroutine then sets one.
    let compiled = Rc::new(Cell::new(false));
    let mut first = {
        let compiled = compiled.clone();
        debugger.js.coroutine_with(move |scope| {
            let code = v8::String::new(scope, src).unwrap();
            let name = v8::String::new(scope, "bp.js").unwrap();
            let origin = v8::ScriptOrigin::new(scope, name.into(), 0, 0, false, 1, None, false, false, false, None);
            v8::Script::compile(scope, code, Some(&origin))?.run(scope)?;
            compiled.set(true);
            v8::String::new(scope, "ok").map(Into::into)
        })
    };

    assert_eq!(finish(&mut first, "").as_deref(), Ok("ok"));

    let ids = Rc::new(RefCell::new(Vec::new()));
    for (n, line) in [(10u32, 0u32), (11, 1)] {
        let ids = ids.clone();
        let session = debugger.session.clone();
        let responses = debugger.responses.clone();
        let mut co = debugger.js.coroutine_with(move |scope| {
            let message = format!(
                r#"{{"id":{n},"method":"Debugger.setBreakpointByUrl","params":{{"lineNumber":{line},"url":"bp.js"}}}}"#
            );
            post(&session, &message);
            let reply = responses.borrow().iter().find(|r| r.starts_with(&format!("{{\"id\":{n},"))).cloned().unwrap();
            let id = reply.split("\"breakpointId\":\"").nth(1).and_then(|r| r.split('"').next()).unwrap().to_string();
            ids.borrow_mut().push(id);
            v8::String::new(scope, "set").map(Into::into)
        });
        assert_eq!(finish(&mut co, "").as_deref(), Ok("set"));
    }

    let ids = ids.borrow().clone();
    let (gone, kept) = if remove_first { (0, 1) } else { (1, 0) };
    post(
        &debugger.session,
        &format!(r#"{{"id":20,"method":"Debugger.removeBreakpoint","params":{{"breakpointId":"{}"}}}}"#, ids[gone]),
    );

    let calls = ["a()", "b()"];
    let mut hits = debugger.js.coroutine(calls[gone]);

    assert!(finish(&mut hits, "").is_ok());
    assert_eq!(debugger.pauses.get(), 0, "the removed breakpoint must not stop");

    let mut hits = debugger.js.coroutine(calls[kept]);

    assert!(finish(&mut hits, "").is_ok());
    assert_eq!(debugger.pauses.get(), 1, "the other breakpoint must still stop");
}

#[test]
fn breakpoint_ids_are_isolate_wide_removing_the_first() {
    breakpoint_ids_are_isolate_wide(true);
}

#[test]
fn breakpoint_ids_are_isolate_wide_removing_the_second() {
    breakpoint_ids_are_isolate_wide(false);
}
