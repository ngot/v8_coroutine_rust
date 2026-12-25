//! Coroutines on one shared V8 isolate.
//!
//! Requires the V8 archive of the `v8-coroutine-sys` crate, built with its `coroutine-local.patch`, which keeps
//! V8's per-thread state in a slot table per coroutine. Each [`CoroutineStack`] owns a stack
//! and its slot table; [`Coroutine::resume`] points V8 at that table, and [`suspend`]
//! releases the isolate with `v8::Unlocker` so V8 archives the coroutine's state.
//! [`park`] instead keeps the isolate locked for a coroutine likely to run next; any other
//! resume, or [`release`], first resumes it so it unlocks on its own stack.
//!
//! The crate never schedules anything: the caller decides which coroutine resumes next.

mod platform;

use std::any::TypeId;
use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::{null, null_mut};
use std::rc::Rc;

use corosensei::stack::{DefaultStack, Stack};
use corosensei::{Coroutine as RawCoroutine, CoroutineResult, Yielder};
use v8::coroutine_local as ffi;

/// Coroutine stack size. Reserved address space; only touched pages are committed.
pub const STACK_SIZE: usize = 512 * 1024;
/// Stack kept below V8's JS limit for V8's own C++ frames and native callbacks.
pub const STACK_MARGIN: usize = 64 * 1024;
/// The smallest stack [`set_stack_size`] gives: Node's floor for a Worker's `stackSizeMb`.
pub const MIN_STACK_SIZE: usize = 192 * 1024;

/// The platform's background thread count [`init`] uses; 0 keeps the default.
static PLATFORM_THREADS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Sets how many background threads the V8 platform runs (at least one); call it before [`init`].
pub fn set_platform_threads(threads: u32) {
    PLATFORM_THREADS.store(threads.max(1), std::sync::atomic::Ordering::Relaxed);
}

/// How big the stacks of a thread are: the address space each one reserves, and how much of it JS
/// may use. The rest is left to native code a callback runs, such as a library that recurses over
/// its input, below V8's own [`STACK_MARGIN`].
///
/// Reserving is cheap: only touched pages are committed, and the kernel is told not to back the
/// reservation with huge pages (see [`CoroutineStack::new`]). Under `vm.overcommit_memory=2` it is
/// not: the kernel charges the whole writable reservation to the commit limit when the stack is
/// made, so 1,000 coroutines of 8 MB charge 8 GB. An embedder reads `/proc/sys/vm/overcommit_memory`
/// and keeps [`StackConfig::DEFAULT`] when it is 2; the fallback in [`CoroutineStack::new`] helps
/// only once that limit is used up. The JS budget alone decides the
/// recursion depth, so a larger reservation never changes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackConfig {
    mapping: usize,
    js_budget: usize,
}

impl StackConfig {
    /// The default: [`STACK_SIZE`] reserved, all of it but [`STACK_MARGIN`] for JS.
    pub const DEFAULT: StackConfig = StackConfig { mapping: STACK_SIZE, js_budget: STACK_SIZE - STACK_MARGIN };

    /// A stack that gives JS `js_budget` bytes (at least [`MIN_STACK_SIZE`] less the margin) and
    /// reserves just enough for it and the margin.
    pub fn new(js_budget: usize) -> Self {
        let js_budget = js_budget.max(MIN_STACK_SIZE - STACK_MARGIN);
        StackConfig { mapping: js_budget + STACK_MARGIN, js_budget }
    }

    /// Reserves `bytes` for the stack, at least the JS budget and the margin. If the system
    /// refuses that much address space (`ulimit -v`, a container, strict overcommit), a stack is
    /// made with the JS budget and the margin only, as before this setting existed.
    pub fn mapping(mut self, bytes: usize) -> Self {
        self.mapping = bytes.max(self.js_budget + STACK_MARGIN);
        self
    }

    /// Bytes of the reservation the stack itself may use before V8 throws a `RangeError`.
    pub fn js_budget(&self) -> usize {
        self.js_budget
    }

    /// Bytes of address space a stack reserves.
    pub fn reserved(&self) -> usize {
        self.mapping
    }
}

impl Default for StackConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

thread_local! {
    /// The configuration of the stacks [`CoroutineStack::new`] makes on this thread.
    static THREAD_STACK: Cell<StackConfig> = const { Cell::new(StackConfig::DEFAULT) };
}

/// Sets the stacks [`CoroutineStack::new`] makes on the calling thread. Call it before the
/// thread's first coroutine: stacks made earlier keep their configuration.
pub fn set_stack_config(config: StackConfig) {
    THREAD_STACK.with(|s| s.set(config));
}

/// The configuration of the stacks [`CoroutineStack::new`] makes on the calling thread.
pub fn stack_config() -> StackConfig {
    THREAD_STACK.with(Cell::get)
}

/// Sets the size of the stacks [`CoroutineStack::new`] makes on the calling thread, at least
/// [`MIN_STACK_SIZE`]: [`StackConfig::new`] of `bytes` less [`STACK_MARGIN`].
pub fn set_stack_size(bytes: usize) {
    set_stack_config(StackConfig::new(bytes.saturating_sub(STACK_MARGIN)));
}

/// The size of the stacks [`CoroutineStack::new`] makes on the calling thread.
pub fn stack_size() -> usize {
    stack_config().reserved()
}

// `v8::Isolate::SetStackLimit(uintptr_t)`: public V8 API the archive exports and rusty_v8 does
// not bind. A member function takes `this` first in both ABIs.
unsafe extern "C" {
    #[cfg_attr(windows, link_name = "?SetStackLimit@Isolate@v8@@QEAAX_K@Z")]
    #[cfg_attr(not(windows), link_name = "_ZN2v87Isolate13SetStackLimitEm")]
    fn v8_isolate_set_stack_limit(isolate: *mut c_void, limit: usize);
}

/// Initializes V8 for coroutines: checks the patch, fits `--stack-size` to [`STACK_SIZE`] (each
/// stack then sets its own limit, see [`CoroutineStack`]), then starts the platform. Set any
/// other V8 flags before the first call; later calls do nothing.
pub fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let version = unsafe { ffi::v8_coroutine_patch_version() };
        assert_eq!(
            version,
            ffi::PATCH_VERSION,
            "linked V8 has coroutine-local patch version {version}, v8-coroutine-sys expects {}; link the ngot/rusty_v8 release built from that patch version",
            ffi::PATCH_VERSION
        );
        v8::V8::set_flags_from_string(&format!("--stack-size={}", (STACK_SIZE - STACK_MARGIN) / 1024));
        // V8's ReportLiveCodeFromStackForGC calls CheckNoArchivedThreads, which FATALs
        // whenever a coroutine is archived, so wasm code GC must stay off while coroutines
        // suspend. The cost is that dead wasm code is never freed. A V8 patch that visits
        // archived stacks is the follow-up.
        v8::V8::set_flags_from_string("--no-wasm-code-gc");
        // Four background threads, as Node's `--v8-pool-size` default and Deno's platform cap.
        // V8 reads 0 as "one per core minus one", which a script that never compiles in the
        // background pays 23 thread starts for.
        let threads = match PLATFORM_THREADS.load(std::sync::atomic::Ordering::Relaxed) {
            0 => std::thread::available_parallelism().map_or(4, |n| n.get() as u32).min(4),
            set => set,
        };
        let platform = v8::new_custom_platform(threads, false, false, platform::Router).make_shared();
        STARTED.store(true, std::sync::atomic::Ordering::Release);
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

/// Set once [`init`] has started the platform.
static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Runs the foreground tasks V8 posted for `isolate` until none is left, without waiting: V8
/// posts some work, such as `FinalizationRegistry` cleanups, to the platform rather than running
/// it. The caller holds the isolate's lock, and no coroutine of it may be suspended mid-task.
/// Does nothing before [`init`].
pub fn pump_platform(isolate: &v8::Isolate) {
    if STARTED.load(std::sync::atomic::Ordering::Acquire) {
        platform::pump(isolate);
    }
}

pub use platform::{
    IsolateTaskSink, forget_isolate, next_task_due, register_isolate_sink, set_task_hook, track_isolate,
    tracked_isolates, unregister_isolate_sink,
};

/// A coroutine's V8 slot table. `Cell` because V8 writes it through a raw pointer.
type Slots = Rc<[Cell<usize>]>;

fn slots_ptr(slots: &Slots) -> *mut usize {
    slots.as_ptr() as *mut usize
}

/// Reserved size of the [`on_native_stack`] stack; only touched pages are committed.
const NATIVE_STACK_SIZE: usize = 8 * 1024 * 1024;

thread_local! {
    static NATIVE_STACK: Cell<Option<DefaultStack>> = const { Cell::new(None) };
}

/// Runs `f` on a separate stack, so recursion over untrusted input does not depend on how much of
/// the coroutine stack JS has already used: V8 leaves native code only [`STACK_MARGIN`].
/// `f` must not call V8 or suspend. A panic in `f` continues in the caller.
pub fn on_native_stack<R>(f: impl FnOnce() -> R) -> R {
    let stack = NATIVE_STACK.take();
    let mut stack = stack.unwrap_or_else(|| DefaultStack::new(NATIVE_STACK_SIZE).expect("allocate native stack"));
    let result = corosensei::on_stack(&mut stack, f);
    NATIVE_STACK.set(Some(stack));
    result
}

/// A stack plus the V8 identity that lives on it. Reuse it across coroutines (see
/// [`Coroutine::into_stack`]): V8 keeps per-thread metadata for every identity it has seen.
///
/// The first coroutine on a stack sets V8's JS limit for that identity to the configured JS
/// budget below the stack's top (never nearer than [`STACK_MARGIN`] to its end), so the limit
/// follows the stack, never `--stack-size`. V8 keeps it with the
/// identity across suspends and reuse, so later coroutines on the stack do not set it again.
pub struct CoroutineStack {
    stack: DefaultStack,
    slots: Slots,
    /// Whether V8 has this stack's JS limit.
    limited: bool,
    /// The JS budget of the configuration the stack was made with.
    js_budget: usize,
}

impl CoroutineStack {
    /// A stack as the calling thread configures them ([`set_stack_config`]).
    ///
    /// The reservation is marked `MADV_NOHUGEPAGE` on Linux: with transparent huge pages on
    /// `always`, the first touch of a reservation of 2 MB or more could otherwise commit a whole
    /// huge page, so a suspended coroutine would cost 2 MB instead of a few pages. When the
    /// configured reservation cannot be mapped, one of the JS budget plus [`STACK_MARGIN`] is.
    pub fn new() -> Self {
        let config = stack_config();
        let stack = DefaultStack::new(config.mapping)
            .or_else(|_| DefaultStack::new(config.js_budget + STACK_MARGIN))
            .expect("allocate coroutine stack");
        no_huge_pages(stack.limit().get(), stack.base().get() - stack.limit().get());
        let slots: Slots = (0..unsafe { ffi::v8_coroutine_slot_count() }).map(|_| Cell::new(0)).collect();
        unsafe {
            ffi::v8_coroutine_slots_init(
                slots_ptr(&slots),
                stack.base().get() as *mut c_void,
                stack.limit().get() as *mut c_void,
            )
        };
        CoroutineStack { stack, slots, limited: false, js_budget: config.js_budget }
    }

    /// Gives the kernel back the pages of the stack that lie more than `keep` bytes below its top,
    /// which a deep native call may have touched (`MADV_DONTNEED` on Linux, a fresh anonymous
    /// mapping over them on macOS: either way the next touch reads zeros and commits a fresh
    /// page). Call it on a stack that is idle, such as one going back to a
    /// pool; the pages a request uses within `keep` stay committed. It first asks the kernel, with one
    /// `mincore` of one page, whether the stack went below that mark, and returns whether it released
    /// pages. Where the system has no such call it does nothing.
    pub fn trim(&mut self, keep: usize) -> bool {
        let (limit, base) = (self.stack.limit().get(), self.stack.base().get());
        let page = page_size();
        let top = base.saturating_sub(keep) & !(page - 1);
        let bottom = limit + page; // the guard page is the lowest
        // One `mincore` of the page below the mark decides whether the stack went that deep.
        if top < bottom + page || !page_resident(top - page) {
            return false;
        }
        release_pages(bottom, top - bottom)
    }

    /// The stack's usable size in bytes.
    pub fn size(&self) -> usize {
        self.stack.base().get() - self.stack.limit().get()
    }

    /// Negative control only: makes coroutines on this stack use `other`'s slot table, which
    /// is what an unpatched V8 does to every coroutine on one OS thread.
    #[doc(hidden)]
    pub fn share_slots_with(&mut self, other: &CoroutineStack) {
        self.slots = other.slots.clone();
    }
}

impl Default for CoroutineStack {
    fn default() -> Self {
        Self::new()
    }
}

/// What a coroutine is resumed with: its next input, or a request to give back the isolate it
/// kept across [`park`].
enum Wake<In> {
    Run(In),
    Release,
}

/// Where [`suspend`] and [`park`] find the running coroutine's yielder and `Locker`. It is the
/// first field of [`Shared`], so a pointer to it also names the coroutine.
struct Current {
    yielder: Cell<*const ()>,
    locker: Cell<*mut ()>,
    input: TypeId,
    slots: *mut usize,
    /// The address V8 treats as this coroutine's JS stack limit; see [`js_stack_limit`].
    js_limit: usize,
    /// The stack's `[limit, base)`, for [`Coroutine::trim_suspended`].
    bounds: (usize, usize),
    /// An address just above the frames of the last suspend, 0 before the first.
    sp: Cell<usize>,
    /// The scopes this coroutine has open, as rusty_v8 counts them per thread of execution
    /// (`v8::exchange_scope_owner`): kept here while the coroutine is not the running one.
    scope_state: Cell<v8::ScopeOwnerState>,
    /// Resumes this coroutine with [`Wake::Release`]; set by [`Coroutine::new`], which knows `R`.
    release: unsafe fn(*const Current),
}

/// A coroutine's state at a stable address: the pool that owns a [`Coroutine`] may move it
/// while it is parked, but a parked holder must stay reachable to be released.
#[repr(C)]
struct Shared<In: 'static, R: 'static> {
    current: Current,
    co: UnsafeCell<ManuallyDrop<Raw<In, R>>>,
}

/// Tells the kernel not to back `[start, start + len)` with transparent huge pages.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn no_huge_pages(start: usize, len: usize) {
    // SAFETY: the range is a mapping the caller owns; the advice changes no contents. A failure
    // (EINVAL on a kernel built without huge pages) is ignored on purpose: such a kernel never
    // backs the mapping with huge pages anyway.
    unsafe { libc::madvise(start as *mut libc::c_void, len, libc::MADV_NOHUGEPAGE) };
}

/// Whether the page at `address` has memory behind it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn page_resident(address: usize) -> bool {
    let mut vec = 0;
    // SAFETY: one page of a mapping the caller owns, and a one byte result vector.
    let rc = unsafe { libc::mincore(address as *mut libc::c_void, 1, &mut vec) };
    rc != 0 || vec & 1 == 1
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn page_resident(_address: usize) -> bool {
    false
}

/// The system's page size, read once.
fn page_size() -> usize {
    static PAGE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *PAGE.get_or_init(|| {
        #[cfg(unix)]
        // SAFETY: `sysconf` reads a constant.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        #[cfg(not(unix))]
        let size = 4096;
        if size > 0 { size as usize } else { 4096 }
    })
}

/// Returns the pages of `[start, start + len)` to the kernel; their contents read as zeros after.
#[cfg(target_os = "linux")]
fn release_pages(start: usize, len: usize) -> bool {
    // SAFETY: the range lies in an idle stack the caller owns, whose contents are dead.
    unsafe { libc::madvise(start as *mut libc::c_void, len, libc::MADV_DONTNEED) == 0 }
}

/// Returns the pages of `[start, start + len)` to the kernel; their contents read as zeros after.
///
/// XNU's `madvise` has no `MADV_DONTNEED` that lets go of anonymous pages: `MADV_DONTNEED` and
/// `MADV_FREE` leave them resident and `MADV_FREE_REUSABLE` only takes them off the footprint.
/// So map fresh pages over the range, with the protection and flags corosensei's `DefaultStack`
/// gives the part of a stack above its guard page.
#[cfg(target_os = "macos")]
fn release_pages(start: usize, len: usize) -> bool {
    // SAFETY: the range lies in an idle stack the caller owns, above its guard page and below its
    // live frames, so replacing the mapping changes nothing that is read again.
    let mapped = unsafe {
        libc::mmap(
            start as *mut libc::c_void,
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANONYMOUS | libc::MAP_PRIVATE | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    // A failed `MAP_FIXED` may have unmapped the range already: the stack then has a hole, which
    // a later mapping could fill, so nothing may run on it again.
    if mapped == libc::MAP_FAILED {
        eprintln!("v8-coroutine: remapping {len} bytes of a stack failed: {}", std::io::Error::last_os_error());
        std::process::abort();
    }
    true
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn release_pages(_start: usize, _len: usize) -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
#[doc(hidden)]
pub fn no_huge_pages(_start: usize, _len: usize) {}

/// The corosensei coroutine under a [`Coroutine`].
type Raw<In, R> = RawCoroutine<Wake<In>, (), R, DefaultStack>;

thread_local! {
    static CURRENT: Cell<*const Current> = const { Cell::new(null()) };
    /// The coroutine parked by [`park`] with the isolate still locked and entered, if any.
    static HELD: Cell<*const Current> = const { Cell::new(null()) };
    /// How many coroutines are being resumed on this thread, one inside another.
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// A coroutine that holds a `v8::Locker` on a shared isolate while it runs.
pub struct Coroutine<In: 'static, R: 'static> {
    shared: Rc<Shared<In, R>>,
    slots: Slots,
}

impl<In: 'static, R: 'static> Coroutine<In, R> {
    /// `f` runs on the coroutine with the isolate locked and entered. The first [`Coroutine::resume`]
    /// input is passed to `f`; later inputs are returned by [`suspend`].
    pub fn new(
        stack: CoroutineStack,
        isolate: Rc<v8::SharedIsolate>,
        f: impl FnOnce(&mut v8::Locker, In) -> R + 'static,
    ) -> Self {
        let slots = slots_ptr(&stack.slots);
        let bounds = (stack.stack.limit().get(), stack.stack.base().get());
        // One page more than the budget, the page the old `limit() + STACK_MARGIN` also counted (the guard
        // page's slot), so a default stack keeps its old address; never inside the margin.
        let limit =
            (stack.stack.base().get() - stack.js_budget - page_size()).max(stack.stack.limit().get() + STACK_MARGIN);
        let js_limit = (!stack.limited).then_some(limit);
        let shared = Rc::new_cyclic(|weak: &std::rc::Weak<Shared<In, R>>| {
            // The body reaches its `Current` through the allocation it lives in; a `Weak` keeps
            // the coroutine from owning itself.
            let cur = weak.as_ptr() as *const Current;
            let co = RawCoroutine::with_stack(stack.stack, move |yielder: &Yielder<Wake<In>, ()>, wake: Wake<In>| {
                let Wake::Run(input) = wake else {
                    unreachable!("a coroutine that never ran was asked to release the isolate")
                };
                let mut locker = isolate.lock();
                if let Some(limit) = js_limit {
                    // SAFETY: the isolate is locked and entered on this coroutine's V8 thread,
                    // and `limit` lies inside this coroutine's stack.
                    unsafe { v8_isolate_set_stack_limit(v8::coroutine_local::isolate_ptr(&locker), limit) };
                }
                // SAFETY: the `Shared` outlives its coroutine's body.
                let cur = unsafe { &*cur };
                cur.yielder.set(yielder as *const Yielder<Wake<In>, ()> as *const ());
                cur.locker.set(&mut locker as *mut v8::Locker as *mut ());
                f(&mut locker, input)
            });
            Shared {
                current: Current {
                    yielder: Cell::new(null()),
                    locker: Cell::new(null_mut()),
                    input: TypeId::of::<In>(),
                    slots,
                    js_limit: limit,
                    bounds,
                    sp: Cell::new(0),
                    scope_state: Cell::new(v8::ScopeOwnerState::NONE),
                    release: release_holder::<In, R>,
                },
                co: UnsafeCell::new(ManuallyDrop::new(co)),
            }
        });
        Coroutine { shared, slots: stack.slots }
    }

    /// The value of slot `index` of this coroutine's V8 slot table. For the layer 2 tests, which
    /// check what V8 wrote where; no code of a program has a use for it.
    #[doc(hidden)]
    pub fn slot_value(&self, index: usize) -> usize {
        self.slots[index].get()
    }

    /// Sets slot `index` of this coroutine's table, as V8 would; for the layer 2 tests only.
    #[doc(hidden)]
    pub fn set_slot_value(&self, index: usize, value: usize) {
        self.slots[index].set(value)
    }

    /// Runs the coroutine until it calls [`suspend`] or [`park`] (`None`) or returns (`Some`).
    ///
    /// A different coroutine parked holding the isolate is first resumed just long enough to give
    /// it back on its own stack, so this coroutine's `Locker` never waits on a lock whose owner
    /// is not running.
    pub fn resume(&mut self, input: In) -> Option<R> {
        let mine = &self.shared.current as *const Current;
        let held = HELD.with(|h| h.replace(null()));
        if !held.is_null() && held != mine {
            // SAFETY: a holder clears `HELD` before it can be dropped (see `Drop`).
            unsafe { ((*held).release)(held) };
        }
        // SAFETY: `self` is borrowed mutably, so nothing else resumes this coroutine.
        match unsafe { resume_raw(&self.shared, Wake::Run(input)) } {
            CoroutineResult::Yield(()) => None,
            CoroutineResult::Return(r) => Some(r),
        }
    }

    pub fn done(&self) -> bool {
        // SAFETY: a shared read; resumes need `&mut self`.
        unsafe { (*self.shared.co.get()).done() }
    }

    /// Gives the kernel back the stack pages of this suspended coroutine that no frame uses: those
    /// below its last suspend point and more than `keep` bytes below the top of the stack. Its
    /// frames, locals and later calls are untouched. A coroutine that suspends between jobs for the
    /// life of its thread, as a pooled request runner does, never returns its stack to
    /// [`CoroutineStack::trim`], and calls this instead after a job that may have recursed deeply.
    ///
    /// It first asks the kernel whether the page just below that boundary is resident (one
    /// `mincore` of one page), and only a stack that went that deep pays for `madvise`. Returns
    /// whether it released pages. `mincore` reports a swapped-out page as not resident, so a stack
    /// whose deep pages are in swap is not trimmed: harmless, but a limit. Does nothing before the
    /// first suspend, or where [`CoroutineStack::trim`] does nothing.
    pub fn trim_suspended(&mut self, keep: usize) -> bool {
        let cur = &self.shared.current;
        let sp = cur.sp.get();
        if sp == 0 || self.done() {
            return false;
        }
        let (limit, base) = cur.bounds;
        // The red zone, and the registers the switch saved below the frame.
        const BELOW_SP: usize = 16 * 1024;
        let page = page_size();
        let top = (base.saturating_sub(keep)).min(sp.saturating_sub(BELOW_SP)) & !(page - 1);
        let bottom = limit + page; // the guard page is the lowest
        if top < bottom + page || !page_resident(top - page) {
            return false;
        }
        release_pages(bottom, top - bottom)
    }

    /// Returns the stack (and its V8 identity) of a finished coroutine for reuse.
    pub fn into_stack(self) -> CoroutineStack {
        assert!(self.done(), "into_stack on an unfinished coroutine");
        let this = ManuallyDrop::new(self);
        // SAFETY: `this` is never used or dropped again, so each field is moved out once.
        let (shared, slots) = unsafe { (std::ptr::read(&this.shared), std::ptr::read(&this.slots)) };
        let Ok(shared) = Rc::try_unwrap(shared) else { unreachable!("a finished coroutine's state has one owner") };
        let js_limit = shared.current.js_limit;
        let co = ManuallyDrop::into_inner(shared.co.into_inner());
        let stack = co.into_stack();
        let js_budget = stack.base().get() - js_limit - page_size();
        CoroutineStack { stack, slots, limited: true, js_budget }
    }
}

/// Resumes `shared`'s coroutine with `wake` on its own slot table, as the running coroutine.
///
/// # Safety
///
/// Nothing else may be resuming the same coroutine.
///
/// Inlined so a resume is one frame fewer: a coroutine that makes a system call deep in its
/// stack lets the kernel overwrite the CPU's return address stack, so every frame under the
/// switch adds a mispredicted return on the way back out.
#[inline(always)]
unsafe fn resume_raw<In, R>(shared: &Shared<In, R>, wake: Wake<In>) -> CoroutineResult<(), R> {
    struct Restore {
        outer: *const Current,
        inner: *const Current,
        /// The scopes the resumer had open.
        scopes: v8::ScopeOwnerState,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            // Back to the resumer's V8 slot table, also if the coroutine panicked: the OS
            // thread's own (null) or, for a nested resume, the outer coroutine's. The coroutine
            // keeps the scopes it still has open, and the resumer gets its own back.
            let outer = self.outer;
            let slots = if outer.is_null() { null_mut() } else { unsafe { (*outer).slots } };
            unsafe { ffi::v8_coroutine_slots_use(slots) };
            unsafe { (*self.inner).scope_state.set(v8::exchange_scope_owner(self.scopes)) };
            CURRENT.with(|c| c.set(outer));
            DEPTH.with(|d| d.set(d.get() - 1));
        }
    }
    DEPTH.with(|d| d.set(d.get() + 1));
    let scopes = v8::exchange_scope_owner(shared.current.scope_state.get());
    let _restore = Restore { outer: CURRENT.with(|c| c.replace(&shared.current)), inner: &shared.current, scopes };
    unsafe { ffi::v8_coroutine_slots_use(shared.current.slots) };
    unsafe { (*shared.co.get()).resume(wake) }
}

/// The type-erased [`Current::release`]: resumes a parked holder so it unlocks on its own stack.
unsafe fn release_holder<In: 'static, R: 'static>(cur: *const Current) {
    // SAFETY: `cur` is the first field of a live `Shared<In, R>` (`repr(C)`).
    let shared = unsafe { &*(cur as *const Shared<In, R>) };
    match unsafe { resume_raw(shared, Wake::Release) } {
        CoroutineResult::Yield(()) => {}
        CoroutineResult::Return(_) => unreachable!("a coroutine finished while releasing"),
    }
}

/// Gives back the isolate a coroutine kept across [`park`], so code outside every coroutine can
/// take its own `Locker` (an inspector session, isolate teardown). Does nothing when no
/// coroutine is parked holding it. Call it where no coroutine is running.
pub fn release() {
    let held = HELD.with(|h| h.replace(null()));
    if !held.is_null() {
        // SAFETY: as in `Coroutine::resume`.
        unsafe { ((*held).release)(held) };
    }
}

impl<In: 'static, R: 'static> Drop for Coroutine<In, R> {
    fn drop(&mut self) {
        if std::ptr::eq(HELD.with(Cell::get), &self.shared.current) {
            release();
        }
        if self.done() {
            // SAFETY: the coroutine is finished and never touched again.
            unsafe { ManuallyDrop::drop(&mut *self.shared.co.get()) };
        }
        // ponytail: an unfinished coroutine is leaked, never unwound: unwinding would run
        // through V8 frames. Finish coroutines before dropping them.
    }
}

fn running() -> &'static Current {
    let cur = CURRENT.with(Cell::get);
    assert!(!cur.is_null(), "v8_coroutine::suspend called outside a coroutine");
    // SAFETY: `cur` belongs to the coroutine running this code, which outlives this call.
    unsafe { &*cur }
}

/// The running coroutine's JS stack limit, or `None` off a coroutine.
///
/// It is an address: the lowest stack pointer at which V8 still runs JS on this coroutine, the
/// JS budget below the top of its stack (never nearer than [`STACK_MARGIN`] to the bottom). The stack grows down, so the room JS has left is
/// `sp - limit`, and V8 throws a `RangeError` once the stack pointer drops below it. The margin
/// below it is for native code. A read of one thread-local and one field, so it is cheap enough
/// to ask where V8 itself must not be entered (a promise reject callback, say) and it runs no JS.
pub fn js_stack_limit() -> Option<usize> {
    let cur = CURRENT.with(Cell::get);
    // SAFETY: `cur` belongs to the coroutine running this code, which outlives this call.
    (!cur.is_null()).then(|| unsafe { (*cur).js_limit })
}

fn check_input<In: 'static>(cur: &Current) {
    assert_eq!(cur.input, TypeId::of::<In>(), "v8_coroutine::suspend::<In> does not match the coroutine's input type");
}

/// Suspends the running coroutine until the next [`Coroutine::resume`], whose input it returns.
/// The isolate is unlocked meanwhile (`v8::Unlocker`), so other coroutines can run JS.
///
/// Call it on a coroutine's own stack, typically from a native callback. `In` must be the
/// coroutine's input type.
pub fn suspend<In: 'static>() -> In {
    let cur = running();
    check_input::<In>(cur);
    let yielder = cur.yielder.get() as *const Yielder<Wake<In>, ()>;
    let locker = cur.locker.get() as *mut v8::Locker<'static>;
    // SAFETY: both point into the running coroutine's frame. Re-borrowing the Locker while
    // the coroutine body also holds it mirrors rusty_v8's own callbacks re-deriving the isolate.
    unsafe { unlock_all(&mut *locker, || wait(&*yielder)) }
}

unsafe extern "C" {
    fn v8__Isolate__Enter(isolate: *mut std::ffi::c_void);
    fn v8__Isolate__Exit(isolate: *mut std::ffi::c_void);
    fn v8__Isolate__TryGetCurrent() -> *mut std::ffi::c_void;
}

/// `Locker::unlock` for a thread whose isolate was entered more than once, as a foreign embedder
/// does when it enters the isolate again around a call into JS (`v8::Isolate::Scope` in an addon).
/// V8 unlocks only an isolate that is exited, so the extra entries are exited first and entered
/// again after the lock is back, which leaves that code's own scopes balanced.
unsafe fn unlock_all<R>(locker: &mut v8::Locker<'static>, f: impl FnOnce() -> R) -> R {
    // SAFETY: the entry stack belongs to this thread, and the lock is held by `locker`.
    unsafe {
        let current = v8__Isolate__TryGetCurrent();
        let mut extra = 0usize;
        if !current.is_null() {
            v8__Isolate__Exit(current);
            while v8__Isolate__TryGetCurrent() == current {
                v8__Isolate__Exit(current);
                extra += 1;
            }
            v8__Isolate__Enter(current);
        }
        let result = locker.unlock(f);
        for _ in 0..extra {
            v8__Isolate__Enter(current);
        }
        result
    }
}

/// Suspends like [`suspend`] but keeps the isolate locked and entered, for a coroutine that is
/// likely the next one resumed, such as a pooled worker coroutine between two jobs: resuming it then
/// costs neither the lock nor V8's thread switch. Any other coroutine's resume, or [`release`],
/// first resumes this one briefly so it unlocks on its own stack, where V8 requires it.
///
/// Inside a nested resume it is a plain [`suspend`].
pub fn park<In: 'static>() -> In {
    let cur = running();
    check_input::<In>(cur);
    if DEPTH.with(Cell::get) != 1 || !HELD.with(Cell::get).is_null() {
        return suspend();
    }
    let yielder = cur.yielder.get() as *const Yielder<Wake<In>, ()>;
    let locker = cur.locker.get() as *mut v8::Locker<'static>;
    HELD.with(|h| h.set(cur));
    note_sp();
    // SAFETY: as in `suspend`.
    match unsafe { (*yielder).suspend(()) } {
        Wake::Run(input) => input,
        // Someone else needs V8: unlock here, on this stack, and wait as `suspend` does.
        Wake::Release => unsafe { unlock_all(&mut *locker, || wait(&*yielder)) },
    }
}

/// Records where the running coroutine is about to switch away, for [`Coroutine::trim_suspended`].
#[inline(never)]
fn note_sp() {
    let x = 0u8;
    running().sp.set(std::hint::black_box(&x) as *const u8 as usize);
}

/// Yields until the coroutine is resumed with an input. A release request finds nothing to give
/// back while the isolate is already unlocked, so it just yields again.
fn wait<In>(yielder: &Yielder<Wake<In>, ()>) -> In {
    loop {
        note_sp();
        if let Wake::Run(input) = yielder.suspend(()) {
            return input;
        }
    }
}
