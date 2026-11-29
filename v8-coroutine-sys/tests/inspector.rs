//! The fork's Rust crate links with its archive: the inspector client hook and the context
//! origin binding are defined on the Rust side and referenced by the archive's `binding.cc`, so a
//! stock `v8` crate fails to link this binary.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Once;

use v8::inspector::{
    Channel, ChannelImpl, StringBuffer, StringView, V8Inspector, V8InspectorClient, V8InspectorClientImpl,
    V8InspectorClientTrustLevel,
};
use v8_coroutine_sys as v8;

struct Client(Rc<Cell<usize>>);

impl V8InspectorClientImpl for Client {
    fn install_additional_command_line_api<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<'s, v8::Object>,
    ) {
        self.0.set(self.0.get() + 1);
        let key = v8::String::new(scope, "marker").unwrap();
        let value = v8::Number::new(scope, 42.0);
        object.set(scope, key.into(), value.into());
    }
}

struct Out(Rc<std::cell::RefCell<Vec<String>>>);

impl ChannelImpl for Out {
    fn send_response(&self, _: i32, message: v8::UniquePtr<StringBuffer>) {
        self.0.borrow_mut().push(message.unwrap().string().to_string());
    }

    fn send_notification(&self, message: v8::UniquePtr<StringBuffer>) {
        self.0.borrow_mut().push(message.unwrap().string().to_string());
    }

    fn flush_protocol_notifications(&self) {}
}

#[test]
fn context_origin_and_command_line_api() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        v8::V8::initialize_platform(v8::new_default_platform(0, false).make_shared());
        v8::V8::initialize();
    });
    let isolate = &mut v8::Isolate::new(Default::default());
    let calls = Rc::new(Cell::new(0));
    let inspector = V8Inspector::create(isolate, V8InspectorClient::new(Box::new(Client(calls.clone()))));
    v8::scope!(let scope, isolate);
    let context = v8::Context::new(scope, Default::default());
    let _scope = &mut v8::ContextScope::new(scope, context);

    let out = Rc::new(std::cell::RefCell::new(Vec::new()));
    let session = inspector.connect(
        1,
        Channel::new(Box::new(Out(out.clone()))),
        StringView::from(&b"{}"[..]),
        V8InspectorClientTrustLevel::FullyTrusted,
    );
    session.dispatch_protocol_message(StringView::from(&br#"{"id":1,"method":"Runtime.enable"}"#[..]));
    inspector.context_created_with_origin(
        context,
        1,
        StringView::from(&b"named"[..]),
        StringView::from(&b"https://example.test"[..]),
        StringView::from(&br#"{"isDefault":false}"#[..]),
    );
    session.dispatch_protocol_message(StringView::from(
        &br#"{"id":2,"method":"Runtime.evaluate","params":{"expression":"marker","contextId":1,"includeCommandLineAPI":true}}"#[..],
    ));

    {
        let seen = out.borrow();
        assert!(
            seen.iter()
                .any(|m| m.contains("executionContextCreated") && m.contains(r#""origin":"https://example.test""#))
        );
        assert!(calls.get() > 0, "the client hook never ran");
        assert!(seen.iter().any(|m| m.contains(r#""id":2"#) && m.contains(r#""value":42"#)));
    }
    inspector.context_destroyed(context);
}
