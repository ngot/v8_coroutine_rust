//! Layer 1: a shared array or struct crosses a serializer through a conveyor, in one isolate and
//! to an isolate on another thread, and keeps its identity.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

use v8::{ValueDeserializerHelper, ValueSerializerHelper};
use v8_coroutine_sys as v8;

struct Writer(Rc<RefCell<Option<v8::SharedValueConveyor>>>);

impl v8::ValueSerializerImpl for Writer {
    fn throw_data_clone_error<'s>(&self, scope: &mut v8::PinScope<'s, '_>, message: v8::Local<'s, v8::String>) {
        let error = v8::Exception::error(scope, message);
        scope.throw_exception(error);
    }

    fn adopt_shared_value_conveyor(&self, _: &mut v8::PinScope<'_, '_>, conveyor: v8::SharedValueConveyor) -> bool {
        *self.0.borrow_mut() = Some(conveyor);
        true
    }
}

struct Reader(Rc<RefCell<Option<v8::SharedValueConveyor>>>);

impl v8::ValueDeserializerImpl for Reader {
    fn get_shared_value_conveyor<'a>(&'a self, _: &mut v8::PinScope<'_, '_>) -> Option<&'a v8::SharedValueConveyor> {
        // The cell is not borrowed again while V8 reads from the conveyor.
        let borrowed = self.0.as_ptr();
        unsafe { (*borrowed).as_ref() }
    }
}

/// The bytes of a message and the conveyor that keeps its shared objects alive.
struct Sent {
    bytes: Vec<u8>,
    conveyor: v8::SharedValueConveyor,
}

// SAFETY: a conveyor moves between threads; the bytes are plain.
unsafe impl Send for Sent {}

fn serialize<'s>(scope: &mut v8::PinScope<'s, '_>, value: v8::Local<'s, v8::Value>) -> Result<Sent, String> {
    let cell = Rc::new(RefCell::new(None));
    let serializer = v8::ValueSerializer::new(scope, Box::new(Writer(cell.clone())));
    let context = scope.get_current_context();
    serializer.write_header();
    match serializer.write_value(context, value) {
        Some(true) => Ok(Sent { bytes: serializer.release(), conveyor: cell.take().expect("a conveyor") }),
        _ => Err("serialize failed".to_string()),
    }
}

fn deserialize<'s>(scope: &mut v8::PinScope<'s, '_>, sent: Sent) -> Option<v8::Local<'s, v8::Value>> {
    let cell = Rc::new(RefCell::new(Some(sent.conveyor)));
    let deserializer = v8::ValueDeserializer::new(scope, Box::new(Reader(cell)), &sent.bytes);
    let context = scope.get_current_context();
    deserializer.read_header(context)?;
    deserializer.read_value(context)
}

fn run<'s>(scope: &mut v8::PinScope<'s, '_>, code: &str) -> v8::Local<'s, v8::Value> {
    let code = v8::String::new(scope, code).unwrap();
    v8::Script::compile(scope, code, None).unwrap().run(scope).unwrap()
}

fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::set_flags_from_string("--harmony-struct");
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

/// The first isolate of the process is the shared space isolate and must be destroyed last, so
/// this one test owns it and drops it after the other thread's isolate is gone.
#[test]
fn a_shared_array_keeps_its_identity_across_a_serializer_and_across_threads() {
    init();
    let isolate = &mut v8::Isolate::new(Default::default());
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let scope = &mut v8::ContextScope::new(scope, context);

    // One isolate: the object that comes back is the one that went in.
    let array = run(scope, "globalThis.m = new SharedArray(4); m[0] = 7; m");
    let first = serialize(scope, array).expect("serializes");
    let back = deserialize(scope, first).expect("deserializes");
    assert!(back.strict_equals(array), "the same shared array");

    // Another thread's isolate reads and writes the same memory.
    let (tx, rx) = mpsc::channel::<Sent>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let sent = serialize(scope, array).expect("serializes again");
    tx.send(sent).unwrap();
    let thread = std::thread::spawn(move || {
        let isolate = &mut v8::Isolate::new(Default::default());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);
        let received = deserialize(scope, rx.recv().unwrap()).expect("deserializes on a thread");
        let global = scope.get_current_context().global(scope);
        let key = v8::String::new(scope, "got").unwrap();
        global.set(scope, key.into(), received);
        assert_eq!(run(scope, "got[0]").number_value(scope), Some(7.0));
        run(scope, "got[1] = 99");
        done_tx.send(()).unwrap();
    });
    done_rx.recv().unwrap();
    thread.join().unwrap();
    assert_eq!(run(scope, "m[1]").number_value(scope), Some(99.0));
}
