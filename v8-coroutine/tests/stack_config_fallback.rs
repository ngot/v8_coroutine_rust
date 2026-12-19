//! A reservation the system refuses is replaced by the JS budget plus the margin, so a stack is
//! never missing because the larger one did not fit. One test, alone in its process: it lowers
//! the address-space limit of the whole process.

#![cfg(target_os = "linux")]

mod common;

use v8_coroutine::{CoroutineStack, STACK_MARGIN, StackConfig};

#[test]
fn falls_back_when_the_address_space_is_limited() {
    common::init("");
    let _js = common::Js::new();
    // Address space in use now.
    let pages: usize = std::fs::read_to_string("/proc/self/statm").unwrap().split(' ').next().unwrap().parse().unwrap();
    let used = pages * 4096;
    let limit = libc::rlimit { rlim_cur: (used + 3 * 1024 * 1024) as _, rlim_max: libc::RLIM_INFINITY };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) }, 0);

    let config = StackConfig::default().mapping(64 * 1024 * 1024);
    v8_coroutine::set_stack_config(config);
    let stack = CoroutineStack::new();
    let budget = config.js_budget() + STACK_MARGIN;
    assert!(stack.size() >= budget && stack.size() < config.reserved(), "{}", stack.size());
    assert!(stack.size() < budget + 8192, "{}", stack.size());
}
