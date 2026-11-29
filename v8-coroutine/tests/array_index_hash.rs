//! Keys that collide in an unseeded hash of decimal strings do not make a table quadratic on a
//! coroutine either: the archive is built with `v8_enable_seeded_array_index_hash`, which mixes the
//! isolate's hash seed into the hash of every string that could be an array index.
//! The workload is the regression test of https://hackerone.com/reports/3511792: 2^17 numeric
//! strings that walk the probe sequence of one bucket, then 2^17 repeats of one string.

mod common;
use common::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn workload(kind: &str) -> String {
    format!(
        r#"
        const payload = [];
        const val = 1234, MOD = 2 ** 19, CHN = 2 ** 17, REP = 2 ** 17;
        if ('{kind}' === 'benign') {{
          for (let i = 0; i < CHN + REP; i++) payload.push(`${{val + i}}`);
        }} else {{
          let j = val + MOD;
          for (let i = 1; i < CHN; i++) {{ payload.push(`${{j}}`); j = (j + i) % MOD; }}
          for (let k = 0; k < REP; k++) payload.push(`${{val}}`);
        }}
        JSON.parse(JSON.stringify({{ data: payload }}));
        'done'
        "#
    )
}

/// Runs `kind` on a coroutine; `None` when it was still running at `limit` and had to be terminated.
fn time(kind: &str, limit: Option<Duration>) -> Option<Duration> {
    common::init("");
    let js = Js::new();
    let handle = js.isolate.lock().thread_safe_handle();
    let done = Arc::new(AtomicBool::new(false));
    if let Some(limit) = limit {
        let done = done.clone();
        std::thread::spawn(move || {
            let end = Instant::now() + limit;
            while Instant::now() < end {
                if done.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            handle.terminate_execution();
        });
    }
    let mut coroutine = js.coroutine(&workload(kind));
    let start = Instant::now();
    let result = coroutine.resume(String::new()).expect("the workload does not suspend");
    let elapsed = start.elapsed();
    done.store(true, Ordering::SeqCst);
    result.ok().map(|_| elapsed)
}

#[test]
fn colliding_numeric_keys_do_not_flood_a_table_on_a_coroutine() {
    let benign = time("benign", None).expect("the benign workload finishes");
    // Node's bound: ten times the benign run, with a floor for a very fast one.
    let limit = (benign * 10).max(Duration::from_secs(5));
    assert!(
        time("malicious", Some(limit)).is_some(),
        "the benign workload took {benign:?}, the colliding one was still running after {limit:?}"
    );
}
