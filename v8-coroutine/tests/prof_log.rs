//! The `--prof` ticker samples a coroutine, not only the V8 thread identity that started it.
//!
//! The ticker kept the identity it was created on and dropped every sample taken under a
//! coroutine's identity as "isolate not locked", so the log held no `tick` lines at all.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

fn log_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .expect("read the profiler's directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .collect()
}

#[test]
fn records_ticks_for_a_coroutine() {
    // The logger names its file after the isolate and writes it to the working directory.
    let dir = std::env::temp_dir().join(format!("v8-coroutine-prof-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create the profiler's directory");
    let previous = std::env::current_dir().expect("read the working directory");
    std::env::set_current_dir(&dir).expect("enter the profiler's directory");

    common::init("--prof");
    {
        let js = common::Js::new();
        // Busy across one suspend, so the sampler sees a restored coroutine too.
        let busy = "function hot(ms) { const end = Date.now() + ms; let n = 0; \
                    while (Date.now() < end) n++; return n; } \
                    hot(400); suspend(); String(hot(100))";
        let mut co = js.coroutine(busy);
        common::start(&mut co);
        assert!(common::finish(&mut co, "").is_ok());
        drop(co.into_stack());
    }

    let files = log_files(&dir);
    let ticks: usize = files
        .iter()
        .map(|path| fs::read_to_string(path).expect("read the profiler's log"))
        .map(|text| text.lines().filter(|line| line.starts_with("tick")).count())
        .sum();

    let _ = std::env::set_current_dir(previous);
    let _ = fs::remove_dir_all(&dir);
    assert!(!files.is_empty(), "the profiler wrote no log");
    assert!(ticks > 10, "only {ticks} tick lines in the profiler's log");
}
