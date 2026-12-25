//! rusty_v8, linked against the V8 archive built with the coroutine-local patch
//! (`coroutine/coroutine-local.patch` on the `coroutine` branch of github.com/ngot/rusty_v8).
//! Re-exported whole, so dependents keep writing `v8::`.

pub use rusty_v8::*;

/// The functions the coroutine-local patch exports.
pub mod coroutine_local {
    use std::ffi::{c_int, c_void};

    /// Must equal `V8_COROUTINE_PATCH_VERSION` in the patch the linked archive was built with.
    pub const PATCH_VERSION: i32 = 33;

    unsafe extern "C" {
        pub fn v8_coroutine_patch_version() -> c_int;
        pub fn v8_coroutine_slot_count() -> usize;
        pub fn v8_coroutine_slots_init(slots: *mut usize, stack_start: *mut c_void, stack_limit: *mut c_void);
        pub fn v8_coroutine_slots_use(slots: *mut usize);
        /// `queue_microtask_function`'s export: a `Local<Function>`'s pointer.
        pub fn v8_coroutine_queue_microtask_function(isolate: *mut c_void) -> *mut c_void;
        /// Jobs in the isolate's default microtask queue.
        pub fn v8_coroutine_microtask_count(isolate: *mut c_void) -> usize;
        /// The owner of the default queue's first job (0 for none), or -1 when it is empty.
        pub fn v8_coroutine_microtask_peek(isolate: *mut c_void) -> isize;
        /// Moves the default queue's first job into the empty, idle queue `to` and stores the
        /// job's owner (a Smi set by `v8_coroutine_microtask_owner`, else 0): 1 when moved, 0
        /// when there is none or the isolate is terminating, -1 when `to` is busy. It returns 2
        /// instead of 1 when the job's data is an object (see `microtask_data`). An object with
        /// embedder fields names its owner in field 0, a Smi.
        pub fn v8_coroutine_microtask_take(isolate: *mut c_void, to: *mut c_void, owner: *mut isize) -> c_int;
        /// Sets the owner that jobs queued from now on carry; 0 clears it. Must fit in 31 bits.
        pub fn v8_coroutine_microtask_owner(isolate: *mut c_void, owner: isize);
        /// The continuation preserved embedder data of the first job of `queue` (null: the default
        /// queue) as a handle in the caller's handle scope, or null when the queue is empty.
        /// Sets the owner that jobs queued from now on carry to the object a `v8::Global` holds,
        /// given the global's slot (the pointer it wraps; see `global_slot`). Needs no scope or lock.
        pub fn v8_coroutine_microtask_owner_slot(isolate: *mut c_void, slot: *mut c_void);
        /// Every job queued from now on in the default queue remembers `turn`, the embedder's id
        /// of the unit of work that queued it; 0 is none.
        pub fn v8_coroutine_microtask_turn(isolate: *mut c_void, turn: u32);
        /// The turn that queued the default queue's first job, or -1 when it is empty.
        pub fn v8_coroutine_microtask_peek_turn(isolate: *mut c_void) -> i64;
        pub fn v8_coroutine_microtask_data(isolate: *mut c_void, queue: *mut c_void) -> *mut c_void;
        /// Lets the one job `queue` holds be followed, in the same checkpoint, by up to `max` further
        /// default-queue jobs of turn `turn` with the same continuation preserved embedder data.
        /// The batch also ends at `v8_coroutine_microtask_stop` and, when `promise` (what a
        /// `Local<Promise>` points at) is not null, once that promise settled.
        pub fn v8_coroutine_microtask_batch(
            isolate: *mut c_void,
            queue: *mut c_void,
            turn: u32,
            max: isize,
            promise: *const c_void,
        );
        /// Ends every batch: the running checkpoint takes no further job.
        pub fn v8_coroutine_microtask_stop(isolate: *mut c_void);
    }

    /// V8's `queueMicrotask` builtin as a new function of the current context. V8 installs it
    /// only under `--enable-queue-microtask`, and never into a context it serializes; this one
    /// can be made while building a snapshot. It queues into its context's queue, and throws a
    /// TypeError for an argument that is not callable.
    pub fn queue_microtask_function<'s>(
        scope: &mut rusty_v8::PinScope<'s, '_>,
    ) -> Option<rusty_v8::Local<'s, rusty_v8::Function>> {
        let isolate: &rusty_v8::Isolate = scope;
        let handle = unsafe { v8_coroutine_queue_microtask_function(isolate_ptr(isolate)) };
        // A `Local` is one pointer to its handle slot, which the export returns.
        (!handle.is_null())
            .then(|| unsafe { std::mem::transmute::<*mut c_void, rusty_v8::Local<'s, rusty_v8::Function>>(handle) })
    }

    /// The slot a `Global` wraps, which `v8_coroutine_microtask_owner_slot` takes. It stays valid
    /// for as long as the `Global` lives.
    pub fn global_slot<T>(global: &rusty_v8::Global<T>) -> *mut c_void {
        use rusty_v8::Handle;
        (unsafe { global.get_unchecked() }) as *const T as *mut c_void
    }

    /// The first job's continuation preserved embedder data as a `Local` in `scope`: any value the
    /// job captured, not only a Smi. `queue` None selects the isolate's default queue; None comes
    /// back for an empty queue.
    pub fn microtask_data<'s>(
        scope: &mut rusty_v8::PinnedRef<'s, rusty_v8::HandleScope<'_, ()>>,
        queue: Option<&rusty_v8::MicrotaskQueue>,
    ) -> Option<rusty_v8::Local<'s, rusty_v8::Value>> {
        let isolate: &rusty_v8::Isolate = scope;
        let raw = isolate_ptr(isolate);
        let queue = queue.map_or(std::ptr::null_mut(), queue_ptr);
        let handle = unsafe { v8_coroutine_microtask_data(raw, queue) };
        // A `Local` is one pointer to its handle slot, which the export returns.
        (!handle.is_null())
            .then(|| unsafe { std::mem::transmute::<*mut c_void, rusty_v8::Local<'s, rusty_v8::Value>>(handle) })
    }

    /// Runs the one job `queue` holds and, in the same checkpoint, up to `max` further
    /// default-queue jobs of turn `turn` with the same continuation preserved embedder data, so a
    /// chain of jobs pays for one checkpoint. No further job is taken once `until` settled, or once
    /// a job or its embedder calls `v8_coroutine_microtask_stop`, which it must do before the
    /// thread leaves the job (suspends or switches coroutines). `queue` must belong to `isolate`.
    pub fn microtask_checkpoint_batch(
        isolate: &mut rusty_v8::Isolate,
        queue: &rusty_v8::MicrotaskQueue,
        turn: u32,
        max: usize,
        until: Option<rusty_v8::Local<rusty_v8::Promise>>,
    ) {
        let until = until.as_deref().map_or(std::ptr::null(), |promise| std::ptr::from_ref(promise).cast());
        let max = isize::try_from(max).unwrap_or(isize::MAX);
        unsafe { v8_coroutine_microtask_batch(isolate_ptr(isolate), queue_ptr(queue), turn, max, until) };
        queue.perform_checkpoint(isolate);
    }

    /// The `v8::Isolate*` the microtask exports take.
    pub fn isolate_ptr(isolate: &rusty_v8::Isolate) -> *mut c_void {
        // `Isolate` and `UnsafeRawIsolatePtr` are both `repr(transparent)` over the pointer.
        unsafe { std::mem::transmute(isolate.as_raw_isolate_ptr()) }
    }

    /// The `v8::MicrotaskQueue*` the microtask exports take.
    pub fn queue_ptr(queue: &rusty_v8::MicrotaskQueue) -> *mut c_void {
        queue as *const rusty_v8::MicrotaskQueue as *mut c_void
    }
}

/// V8's own trace events (GC phases, compilation, execution), recorded through the platform's
/// libplatform `TracingController` and returned as Chrome trace JSON objects.
pub mod trace {
    use std::ffi::{CString, c_char, c_int};

    unsafe extern "C" {
        fn v8_trace_start(categories: *const *const c_char, count: usize) -> c_int;
        fn v8_trace_stop();
        fn v8_trace_take(data: *mut *const c_char) -> usize;
        fn v8_trace_now_us() -> i64;
    }

    /// Records the given categories, replacing any earlier list. False when the platform has no
    /// libplatform controller (before `V8::initialize_platform`).
    pub fn start(categories: &[String]) -> bool {
        let owned: Vec<CString> = categories.iter().filter_map(|name| CString::new(name.as_str()).ok()).collect();
        let pointers: Vec<*const c_char> = owned.iter().map(|name| name.as_ptr()).collect();
        unsafe { v8_trace_start(pointers.as_ptr(), pointers.len()) != 0 }
    }

    /// Stops recording; what was recorded stays for [`take`].
    pub fn stop() {
        unsafe { v8_trace_stop() }
    }

    /// V8's trace clock in microseconds, the base of the timestamps [`take`] returns.
    pub fn now_us() -> i64 {
        unsafe { v8_trace_now_us() }
    }

    /// The events recorded since the last call, as comma separated JSON objects.
    pub fn take() -> String {
        let mut data: *const c_char = std::ptr::null();
        let len = unsafe { v8_trace_take(&mut data) };
        if data.is_null() || len == 0 {
            return String::new();
        }
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) }).into_owned()
    }
}

/// Reusable own-property layouts, the fast-object shape stock V8 cannot hand an embedder.
///
/// A shape is a V8 map with a chosen prototype, including null, and a fixed list of own data
/// properties in fast mode, plus the field offset of each property. An object allocated from a
/// shape needs no name hashing and no map transition per property: one allocation and one store
/// per field. The map is kept alive by a `Global` handle inside the shape, so it survives every
/// GC, and the shape must outlive every object allocated from it.
///
/// The shape is affine to the isolate that created it and must be released before that isolate is
/// disposed, which `Drop` does.
pub mod object_shape {
    use std::ffi::c_void;

    use rusty_v8 as v8;

    unsafe extern "C" {
        /// Builds a shape, or returns null when the layout cannot be a fast map.
        fn v8_object_shape_new(
            isolate: *mut c_void,
            prototype_or_null: *const c_void,
            names: *const *const c_void,
            count: usize,
        ) -> *mut c_void;
        fn v8_object_shape_release(shape: *mut c_void);
        fn v8_object_shape_field_count(shape: *const c_void) -> usize;
        /// Allocates one object from the shape and fills every field, in one step.
        fn v8_object_shape_new_object(
            isolate: *mut c_void,
            shape: *const c_void,
            values: *const *const c_void,
            count: usize,
        ) -> *const c_void;
        /// Builds many rows from one shape in a single call.
        fn v8_object_shape_new_objects(
            isolate: *mut c_void,
            shape: *const c_void,
            fields: *const u32,
            columns: usize,
            kinds: *const u8,
            numbers: *const f64,
            values: *const *const c_void,
            value_count: usize,
            rows: usize,
        ) -> *const c_void;
    }

    /// The shape's properties, in the order their names were given.
    pub struct ObjectShape {
        raw: *mut c_void,
    }

    impl ObjectShape {
        /// Builds a shape whose own properties are `names`, in that order, under `prototype`.
        ///
        /// `prototype` is `None` for a null prototype. Returns `None` when V8 cannot keep the
        /// layout in fast mode: no names, 128 names or more, an array-index name such as `"0"`, a
        /// repeated name, or a property that would not fit in the object body.
        #[must_use]
        pub fn new<'s, 'i>(
            scope: &v8::PinScope<'s, 'i>,
            prototype: Option<v8::Local<'s, v8::Value>>,
            names: &[v8::Local<'s, v8::String>],
        ) -> Option<Self> {
            // `Local<T>` is `repr(C)` over one pointer, so a slice of handles is the pointer
            // array the export reads.
            let count = names.len();
            let names = names.as_ptr() as *const *const v8::String as *const *const c_void;
            let prototype = prototype.map_or(std::ptr::null(), |value| &*value as *const v8::Value as *const c_void);
            let raw = unsafe { v8_object_shape_new(isolate_ptr(scope), prototype, names, count) };
            (!raw.is_null()).then_some(Self { raw })
        }

        /// The number of own properties, which is also the number of values a row needs.
        #[must_use]
        pub fn len(&self) -> usize {
            unsafe { v8_object_shape_field_count(self.raw) }
        }

        #[must_use]
        pub fn is_empty(&self) -> bool {
            self.len() == 0
        }

        /// Allocates one object from the shape and writes `values` to its fields in order.
        ///
        /// Returns `None` when `values` is not exactly `len()` long or V8 cannot allocate.
        #[must_use]
        pub fn new_object<'s>(
            &self,
            scope: &v8::PinScope<'s, '_>,
            values: &[v8::Local<'s, v8::Value>],
        ) -> Option<v8::Local<'s, v8::Object>> {
            if values.len() != self.len() {
                return None;
            }
            let values = values.as_ptr() as *const *const v8::Value as *const *const c_void;
            let object = unsafe { v8_object_shape_new_object(isolate_ptr(scope), self.raw, values, self.len()) };
            // SAFETY: the export built the handle in the caller's current handle scope, which is
            // `scope`, and `Local` is `repr(C)` over the one pointer V8's `Local` holds.
            (!object.is_null()).then(|| unsafe { std::mem::transmute(object) })
        }

        /// Builds `rows` objects from a cell plan and returns them as an array.
        ///
        /// `kinds` and `numbers` hold one entry per cell in row-major order, `fields` one field
        /// index per column, and `values` the handle for every cell whose kind is 2. Kind 0 is
        /// null, kind 1 is the number from `numbers`, and kind 2 is the next value from `values`.
        ///
        /// This exists for results large enough that a call per row would spend its time in
        /// handle-scope bookkeeping: the rows and their boxed numbers live inside the call.
        #[must_use]
        pub fn new_objects<'s>(
            &self,
            scope: &v8::PinScope<'s, '_>,
            fields: &[u32],
            kinds: &[u8],
            numbers: &[f64],
            values: &[v8::Local<'s, v8::Value>],
            rows: usize,
        ) -> Option<v8::Local<'s, v8::Array>> {
            if fields.is_empty() || kinds.len() != rows * fields.len() {
                return None;
            }
            let value_count = values.len();
            let values = values.as_ptr() as *const *const v8::Value as *const *const c_void;
            let array = unsafe {
                v8_object_shape_new_objects(
                    isolate_ptr(scope),
                    self.raw,
                    fields.as_ptr(),
                    fields.len(),
                    kinds.as_ptr(),
                    numbers.as_ptr(),
                    values,
                    value_count,
                    rows,
                )
            };
            // SAFETY: the export escaped the array into the caller's scope, which is `scope`.
            (!array.is_null()).then(|| unsafe { std::mem::transmute(array) })
        }
    }

    impl Drop for ObjectShape {
        fn drop(&mut self) {
            unsafe { v8_object_shape_release(self.raw) };
        }
    }

    fn isolate_ptr(scope: &v8::PinScope<'_, '_>) -> *mut c_void {
        // `Isolate` and `UnsafeRawIsolatePtr` are both `repr(transparent)` over the pointer.
        unsafe { std::mem::transmute(scope.as_raw_isolate_ptr()) }
    }
}
