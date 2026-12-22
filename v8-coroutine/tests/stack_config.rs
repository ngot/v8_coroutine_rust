//! `StackConfig` separates what a stack reserves from what JS may use: a larger reservation does
//! not change the recursion depth, native code has the rest, and a reservation is not backed by
//! huge pages.

mod common;

use v8_coroutine::{Coroutine, CoroutineStack, STACK_MARGIN, STACK_SIZE, StackConfig, js_stack_limit};

const FLAGS: &str = "--no-freeze-flags-after-init --no-sparkplug --no-maglev --no-turbofan";

#[inline(never)]
fn sp() -> usize {
    let x = 0u8;
    std::hint::black_box(&x) as *const u8 as usize
}

#[test]
fn the_default_is_the_old_stack() {
    assert_eq!(StackConfig::default().reserved(), STACK_SIZE);
    assert_eq!(StackConfig::default().js_budget(), STACK_SIZE - STACK_MARGIN);
    assert_eq!(StackConfig::new(STACK_SIZE - STACK_MARGIN), StackConfig::default());
}

#[test]
fn a_larger_reservation_keeps_the_room_for_js() {
    common::init(FLAGS);
    let js = common::Js::new();
    // Bytes between the first frame and the JS limit. Recursion depth follows it, but varies by
    // tens of percent between runs (feedback vectors allocate lazily), so it is not compared.
    let room = || {
        let mut c =
            Coroutine::new(CoroutineStack::new(), js.isolate.clone(), |_, ()| (sp(), js_stack_limit().unwrap()));
        let (at, limit) = c.resume(()).unwrap();
        at - limit
    };
    let default_room = room();
    v8_coroutine::set_stack_config(StackConfig::default().mapping(8 * 1024 * 1024));
    // The same budget, so the same room for JS to the byte, whatever the reservation.
    assert_eq!(room(), default_room);
    // The budget alone moves it, by what it grew.
    let bigger = StackConfig::new(2 * STACK_SIZE).mapping(8 * 1024 * 1024);
    v8_coroutine::set_stack_config(bigger);
    assert_eq!(room(), default_room + bigger.js_budget() - StackConfig::default().js_budget());
    v8_coroutine::set_stack_config(StackConfig::default());
}

#[test]
fn native_code_has_the_reservation_below_the_budget() {
    common::init(FLAGS);
    let js = common::Js::new();
    let config = StackConfig::default().mapping(8 * 1024 * 1024);
    v8_coroutine::set_stack_config(config);
    let stack = CoroutineStack::new();
    assert!(stack.size() >= config.reserved());
    let size = stack.size();
    let mut c = Coroutine::new(stack, js.isolate.clone(), |_, ()| (sp(), js_stack_limit().unwrap()));
    let (at, limit) = c.resume(()).unwrap();
    v8_coroutine::set_stack_config(StackConfig::default());
    // JS stops 448 KB (and a page, up to 64 KB) below the top, and 7.5 MB of the stack lie below that limit.
    assert!(at - limit < config.js_budget() + 64 * 1024, "sp {at:#x}, limit {limit:#x}");
    assert!(size - (at - limit) > 7 * 1024 * 1024, "{size}");
}

/// The address range of an smaps entry's first word, `<lo>-<hi>`; none for a field name.
#[cfg(target_os = "linux")]
fn range(word: &str) -> Option<(usize, usize)> {
    let (lo, hi) = word.split_once('-')?;
    Some((usize::from_str_radix(lo, 16).ok()?, usize::from_str_radix(hi, 16).ok()?))
}

/// `VmFlags` and `AnonHugePages` of the smaps entry holding `address`.
#[cfg(target_os = "linux")]
fn smaps(address: usize) -> (Vec<String>, usize) {
    let text = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let mut inside = false;
    let (mut flags, mut huge) = (Vec::new(), 0);
    for line in text.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        if let Some((lo, hi)) = range(first) {
            inside = lo <= address && address < hi;
            continue;
        }
        if !inside {
            continue;
        }
        if let Some(rest) = line.strip_prefix("VmFlags:") {
            flags = rest.split_whitespace().map(str::to_string).collect();
        }
        if let Some(rest) = line.strip_prefix("AnonHugePages:") {
            huge += rest.trim().trim_end_matches("kB").trim().parse::<usize>().unwrap();
        }
    }
    (flags, huge)
}

/// With transparent huge pages on `always` a mapping of 2 MB or more gets a huge page on its
/// first touch. The probe marks a mapping `MADV_HUGEPAGE`, as `always` would, and shows that the
/// advice a stack gets keeps a touched page from becoming a huge one. Skipped where the kernel
/// does not back the probe mapping with a huge page at all.
#[cfg(target_os = "linux")]
#[test]
fn a_stack_is_not_backed_by_huge_pages() {
    common::init("");
    let size = 8 * 1024 * 1024;
    let map = || unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            2 * size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANONYMOUS | libc::MAP_PRIVATE,
            -1,
            0,
        );
        assert_ne!(p, libc::MAP_FAILED);
        // A 2 MB aligned start inside the mapping.
        let start = (p as usize + (2 << 20) - 1) & !((2 << 20) - 1);
        (p, start)
    };
    let touch = |start: usize| unsafe { std::ptr::write_volatile(start as *mut u8, 1) };

    // The control: huge pages wanted. The kernel falls back to small pages when it has no free
    // huge page at that moment, so the control tries until one succeeds.
    let mut control_huge = 0;
    for _ in 0..200 {
        let (control, start) = map();
        unsafe { libc::madvise(start as *mut _, size, libc::MADV_HUGEPAGE) };
        touch(start);
        control_huge = smaps(start).1;
        unsafe { libc::munmap(control, 2 * size) };
        if control_huge > 0 {
            break;
        }
    }
    if control_huge == 0 {
        eprintln!("skipped: the kernel gives no huge page to a MADV_HUGEPAGE mapping");
        return;
    }

    // The same, then the advice a stack gets: as many tries as the control needed at most.
    for _ in 0..200 {
        let (probe, start) = map();
        unsafe { libc::madvise(start as *mut _, size, libc::MADV_HUGEPAGE) };
        v8_coroutine::no_huge_pages(start, size);
        touch(start);
        let (flags, huge) = smaps(start);
        unsafe { libc::munmap(probe, 2 * size) };
        assert!(flags.iter().any(|f| f == "nh"), "{flags:?}");
        assert_eq!(huge, 0, "control {control_huge} kB");
    }

    // A real stack carries the advice.
    v8_coroutine::set_stack_config(StackConfig::default().mapping(size));
    let stack = CoroutineStack::new();
    let js = common::Js::new();
    let mut c = Coroutine::new(stack, js.isolate.clone(), |_, ()| sp());
    let at = c.resume(()).unwrap();
    v8_coroutine::set_stack_config(StackConfig::default());
    let (flags, huge) = smaps(at);
    assert!(flags.iter().any(|f| f == "nh"), "{flags:?}");
    assert_eq!(huge, 0);
}

/// Resident kilobytes (`Rss`) of the smaps entries from `address` down to the stack's start, as
/// the stack mapping is one guard entry and one writable one.
#[cfg(target_os = "linux")]
fn rss_kb(address: usize) -> usize {
    let text = std::fs::read_to_string("/proc/self/smaps").unwrap();
    let mut inside = false;
    let mut total = 0;
    for line in text.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        if let Some((lo, hi)) = range(first) {
            inside = lo <= address && address < hi;
            continue;
        }
        if inside && let Some(rest) = line.strip_prefix("Rss:") {
            total += rest.trim().trim_end_matches("kB").trim().parse::<usize>().unwrap();
        }
    }
    total
}

/// Resident kilobytes of the 7 MB of stack below `address`, from `mincore`, and of its page.
#[cfg(target_os = "macos")]
fn rss_kb(address: usize) -> usize {
    // SAFETY: reads a system constant.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let top = (address & !(page - 1)) + page;
    let len = 7 * 1024 * 1024;
    let mut pages = vec![0; len / page];
    // SAFETY: the range lies inside a stack mapping of 8 MB, and `pages` has a byte per page.
    let rc = unsafe { libc::mincore((top - len) as *mut libc::c_void, len, pages.as_mut_ptr()) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    pages.iter().filter(|&&p| p & 1 == 1).count() * page / 1024
}

/// Touches `bytes` of the stack below the caller.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline(never)]
fn deep(bytes: usize) -> usize {
    let mut page = [0u8; 4096];
    page[0] = 1;
    std::hint::black_box(&mut page);
    if bytes > 4096 { deep(bytes - 4096) + page[0] as usize } else { page[0] as usize }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn trim_returns_the_deep_pages_of_an_idle_stack() {
    common::init("");
    let js = common::Js::new();
    v8_coroutine::set_stack_config(StackConfig::default().mapping(8 * 1024 * 1024));
    let mut c = Coroutine::new(CoroutineStack::new(), js.isolate.clone(), |_, ()| {
        deep(6 * 1024 * 1024);
        sp()
    });
    let at = c.resume(()).unwrap();
    v8_coroutine::set_stack_config(StackConfig::default());
    let used = rss_kb(at);
    assert!(used > 6 * 1024, "{used} kB");
    let mut stack = c.into_stack();
    assert!(stack.trim(512 * 1024));
    assert!(!stack.trim(512 * 1024), "nothing left");
    let kept = rss_kb(at);
    assert!(kept < 1024, "{kept} kB left of {used} kB");
    // A trimmed stack runs the next coroutine as before.
    let mut again = Coroutine::new(stack, js.isolate.clone(), |_, ()| deep(1024 * 1024));
    assert!(again.resume(()).is_some());
}

/// Recurses `pages` frames of a page each, filled with a pattern, suspends at the bottom, and
/// checks every frame's pattern on the way back.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline(never)]
fn pattern(pages: usize, seed: u8) -> usize {
    let mut page = [seed; 4096];
    std::hint::black_box(&mut page);
    let below = if pages > 1 {
        pattern(pages - 1, seed.wrapping_add(1))
    } else {
        v8_coroutine::suspend::<()>();
        0
    };
    assert!(page.iter().all(|&b| b == seed), "a live frame was trimmed");
    below + 1
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn trim_suspended_keeps_the_live_frames() {
    common::init("");
    let js = common::Js::new();
    v8_coroutine::set_stack_config(StackConfig::default().mapping(8 * 1024 * 1024));
    let mut c = Coroutine::new(CoroutineStack::new(), js.isolate.clone(), |_, ()| {
        // Dead depth first, then live frames across a suspend.
        deep(6 * 1024 * 1024);
        let live = pattern(64, 7);
        (sp(), live)
    });
    v8_coroutine::set_stack_config(StackConfig::default());
    assert!(c.resume(()).is_none());
    assert!(c.trim_suspended(512 * 1024), "the stack had been deep");
    // Nothing left to give back.
    assert!(!c.trim_suspended(512 * 1024));
    let (at, live) = c.resume(()).expect("finishes");
    assert_eq!(live, 64);
    assert!(rss_kb(at) < 1536, "{} kB", rss_kb(at));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn trim_suspended_skips_a_shallow_stack() {
    common::init("");
    let js = common::Js::new();
    let mut c = Coroutine::new(CoroutineStack::new(), js.isolate.clone(), |_, ()| {
        v8_coroutine::suspend::<()>();
    });
    assert!(c.resume(()).is_none());
    assert!(!c.trim_suspended(256 * 1024));
    assert!(c.resume(()).is_some());
}

/// Cost of `trim_suspended`: `cargo test --release -p v8-coroutine --test stack_config -- --ignored --nocapture cost`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore]
fn trim_suspended_cost() {
    common::init("");
    let js = common::Js::new();
    let mut c = Coroutine::new(CoroutineStack::new(), js.isolate.clone(), |_, ()| {
        loop {
            v8_coroutine::suspend::<()>();
        }
    });
    assert!(c.resume(()).is_none());
    let n = 200_000;
    let t = std::time::Instant::now();
    for _ in 0..n {
        assert!(!c.trim_suspended(256 * 1024));
    }
    eprintln!("shallow (mincore only): {} ns per call", t.elapsed().as_nanos() / n);

    v8_coroutine::set_stack_config(StackConfig::default().mapping(8 * 1024 * 1024));
    let mut d = Coroutine::new(CoroutineStack::new(), js.isolate.clone(), |_, ()| {
        loop {
            deep(2 * 1024 * 1024);
            v8_coroutine::suspend::<()>();
        }
    });
    v8_coroutine::set_stack_config(StackConfig::default());
    let n = 20_000;
    let mut spent = std::time::Duration::ZERO;
    for _ in 0..n {
        d.resume(());
        let t = std::time::Instant::now();
        assert!(d.trim_suspended(256 * 1024));
        spent += t.elapsed();
    }
    eprintln!("after 2 MB of native use (mincore, release): {} ns per call", spent.as_nanos() / n as u128);
}
