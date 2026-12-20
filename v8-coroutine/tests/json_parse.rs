//! JSON.parse on a shared isolate: the escaped-key transition fix and the continuation stack.
//!
//! Two V8 fixes are covered. Escaped property keys must not match a hidden-class transition by
//! their raw source bytes, because transitions are isolate-global and a parse planted a wrong
//! key for a later, unrelated parse. A rejected document must leave the parser's handle scopes
//! balanced at any depth, also when a coroutine suspends and resumes around the parse.

mod common;
use common::{Js, start};

fn init() {
    common::init("--expose-gc");
}

/// Parses A then B for every pair of keys on three prefixes, and counts the pairs where the
/// keys of B come back different. The keys include every escape shape: one and two decoded
/// characters, `\uXXXX`, an escaped backslash, and the empty key.
const ESCAPED_KEY_PAIRS: &str = r#"
const src = (ks) => '{' + ks.map((k) => JSON.stringify(k) + ':1').join(',') + '}';
const keys = ["\n", "\u0001", "\\", "a", '"', "\t", "b", "\\n", "", "/", "\r\r", "A"];
let pairs = 0, wrong = [];
for (const p of ["p1", "p2", ""]) for (const a of keys) for (const b of keys) if (a !== b) {
  const pre = p ? [p] : [];
  const A = [...pre, a], B = [...pre, b];
  JSON.parse(src(A));
  const got = Object.keys(JSON.parse(src(B)));
  pairs++;
  if (JSON.stringify(got) !== JSON.stringify(B)) wrong.push(JSON.stringify(A) + ' then ' + JSON.stringify(B) + ' -> ' + JSON.stringify(got));
}
pairs + ' pairs, ' + wrong.length + ' wrong' + (wrong.length ? ': ' + wrong.slice(0, 5).join('; ') : '')
"#;

/// The cases of V8's own regress-json-escaped-key-transition.js, on values and not only keys.
const ESCAPED_KEY_VALUES: &str = r#"
const eq = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const bad = [];
JSON.parse('{"\\r":3,"\\\\":4}');
if (!eq(Object.keys(JSON.parse('{"\\r":1,"\\f":2}')), ['\r', '\f'])) bad.push('r-f');
JSON.parse('{"\\t":1,"\\\\r":2}');
if (!eq(Object.keys(JSON.parse('{"\\t":1,"\\r\\r":2}')), ['\t', '\r\r'])) bad.push('multi');
JSON.parse('{"x":1,"\\\\":2}');
if (!eq(Object.keys(JSON.parse('{"x":1,"\\u0041":2}')), ['x', 'A'])) bad.push('unicode');
JSON.parse('{"p":1,"\\\\":0}');
JSON.parse('{"p":1,"\\\\":0,"\\t":0}');
const o = JSON.parse('{"p":1,"\\t":"a","\\\\":"b"}');
if (Object.keys(o).length !== 3 || o['\t'] !== 'a' || o['\\'] !== 'b') bad.push('destroyed');
const n = JSON.parse('{"a":{"p":1,"\\\\":9},"b":{"p":1,"\\\\":"A","\\t":7},"c":{"p":1,"\\t":7,"\\\\":"B"}}');
if (Object.keys(n.c).length !== 3 || n.c['\t'] !== 7 || n.c['\\'] !== 'B') bad.push('nested');
const e = JSON.parse('{"a":1,"":2,"b":3}');
if (!eq(Object.keys(e), ['a', '', 'b']) || e[''] !== 2) bad.push('empty');
bad.length ? 'bad: ' + bad.join(',') : 'ok'
"#;

/// Rejected documents: depth and the place of the error vary, objects and arrays mix, and a
/// valid parse afterwards must still be right. Returns "ok" or the first failure.
fn rejected_documents(tag: &str) -> String {
    format!(
        r#"
const tag = {tag:?};
const depths = [1, 2, 3, 5, 16, 17, 100, 1000, 20000];
const open = (d, k) => Array.from({{ length: d }}, (_, i) => (i % 2 ? '[' : '{{"k' + k + i + '":')).join('');
const close = (d) => Array.from({{ length: d }}, (_, i) => d - 1 - i).map((i) => (i % 2 ? ']' : '}}')).join('');
const shapes = (d) => {{
  const o = open(d, tag), c = close(d);
  return [
    ['error at the innermost value', o + '@' + c],
    ['unterminated', o + '1'],
    ['trailing garbage', o + '1' + c + '@'],
    ['trailing comma inside', o + '1,' + c],
    ['bad escape in a key', o.replace(/"k/, '"\\q') + '1' + c],
    ['error in the middle', o + '1' + c.slice(0, c.length >> 1) + '@'],
    ['empty', ''],
  ];
}};
let failures = [], parsed = 0;
for (const d of depths) {{
  for (const [what, text] of shapes(d)) {{
    let threw = false;
    try {{ JSON.parse(text); }} catch (e) {{ threw = e instanceof SyntaxError; }}
    if (!threw) failures.push('depth ' + d + ' ' + what + ' was not rejected');
    // A good parse of the same depth right after: the scopes of the rejected one are gone.
    const good = JSON.parse(open(d, tag) + '1' + close(d));
    let v = good, n = 0;
    while (typeof v === 'object' && v !== null) {{ v = Array.isArray(v) ? v[0] : Object.values(v)[0]; n++; }}
    if (n !== d || v !== 1) failures.push('depth ' + d + ' valid parse after ' + what + ' gave depth ' + n);
    parsed++;
  }}
}}
failures.length ? parsed + ' parses: ' + failures.slice(0, 3).join('; ') : 'ok'
"#
    )
}

#[test]
fn escaped_key_pairs_keep_their_decoded_keys() {
    init();
    let js = Js::new();
    for round in 0..2 {
        // Transitions persist in the isolate, so the second round starts with all of them planted.
        let mut c = js.coroutine(ESCAPED_KEY_PAIRS);
        let got = c.resume(String::new()).expect("finished").expect("no exception");
        assert!(got.ends_with(" 0 wrong"), "round {round}: {got}");
    }
}

#[test]
fn escaped_key_regression_cases() {
    init();
    let js = Js::new();
    let mut c = js.coroutine(ESCAPED_KEY_VALUES);
    assert_eq!(c.resume(String::new()), Some(Ok("ok".into())));
}

#[test]
fn rejected_documents_at_many_depths() {
    init();
    let js = Js::new();
    let mut c = js.coroutine(&rejected_documents("a"));
    assert_eq!(c.resume(String::new()), Some(Ok("ok".into())));
}

/// Two coroutines parse a rejected document, suspend, and parse again with a reviver that
/// suspends too, while a third runs a full GC between every switch. Each must see only its own
/// results, and the scopes of the rejected parse must not outlive it.
#[test]
fn rejected_parse_then_suspend_gc_resume_parse() {
    init();
    let js = Js::new();
    let src = "const r = [];\n\
        for (let i = 0; i < 20; i++) {\n\
          try { JSON.parse('[{\"a\":[1,2,{\"b\":' + i + ',}]}]'); r.push('accepted'); } catch (e) { r.push(e.name); }\n\
          suspend();\n\
          const v = JSON.parse('{\"x\\\\ty\":[{\"z\\\\n\":' + i + '}]}', (k, v) => { if (k === 'z\\n') suspend(); return v; });\n\
          r.push(Object.keys(v)[0] + Object.keys(v['x\\ty'][0])[0] + v['x\\ty'][0]['z\\n']);\n\
        }\n\
        r.join(',')";
    let gc = |js: &Js| {
        let mut c = js.coroutine("for (let i = 0; i < 3; i++) gc(); 'collected'");
        assert_eq!(c.resume(String::new()), Some(Ok("collected".into())));
    };
    let (mut a, mut b) = (js.coroutine(src), js.coroutine(src));
    start(&mut a);
    start(&mut b);
    gc(&js);
    let want = (0..20).map(|i| format!("SyntaxError,x\tyz\n{i}")).collect::<Vec<_>>().join(",");
    let (mut out_a, mut out_b) = (None, None);
    for i in 0..20 {
        // Out of the rejected-parse suspend, to the reviver's suspend.
        assert!(a.resume(String::new()).is_none());
        gc(&js);
        assert!(b.resume(String::new()).is_none());
        gc(&js);
        // Out of the reviver, to the next rejected-parse suspend or to the end; B first this time.
        let rb = b.resume(String::new());
        gc(&js);
        let ra = a.resume(String::new());
        assert_eq!(ra.is_some(), i == 19, "A turn {i}");
        assert_eq!(rb.is_some(), i == 19, "B turn {i}");
        out_a = ra;
        out_b = rb;
    }
    assert_eq!(out_a, Some(Ok(want.clone())));
    assert_eq!(out_b, Some(Ok(want)));
}

/// The rejected-parse loop on a coroutine that never suspends: handles of 100,000 rejected
/// documents must not pile up in the coroutine's scope, so a GC afterwards still reclaims them.
#[test]
fn many_rejected_parses_leave_no_handles_behind() {
    init();
    let js = Js::new();
    let mut c = js.coroutine(
        "let n = 0;\n\
         for (let i = 0; i < 100000; i++) {\n\
           try { JSON.parse('[[[[{\"k\\\\n\":[1,2,3,' + i + ',]}]]]]'); } catch (e) { n++; }\n\
         }\n\
         gc();\n\
         n",
    );
    assert_eq!(c.resume(String::new()), Some(Ok("100000".into())));
}
