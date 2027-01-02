# 🧵 v8_coroutine_rust

### ⚠️ TL;DR

Many stackful coroutines on **one shared V8 isolate**, each suspending in native code and resuming in any order.
Stock V8 cannot do this: it keeps per-thread state in C++ `thread_local`s, so two coroutines on one OS thread corrupt each other.
These crates link rusty_v8 against a V8 built with the coroutine-local patch from the [ngot/rusty_v8](https://github.com/ngot/rusty_v8/tree/coroutine) fork, which moves that state into a slot table per coroutine.

## 📦 Crates

| Crate                                     | What                                                                                                                               |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| 🧵 [`v8-coroutine`](v8-coroutine)         | `Coroutine`, `CoroutineStack`, `suspend`, `park`, `init`: coroutines on a shared isolate, plus the patch's per-variable test suite |
| 🧬 [`v8-coroutine-sys`](v8-coroutine-sys) | rusty_v8 (the fork's Rust crate at one release tag) re-exported, and bindings to the patch's exports (`coroutine_local`, `object_shape`, `trace`)      |

## 🚀 Using them

Depend on a release tag of this repository, and name the matching V8 release in your own `.cargo/config.toml`, because Cargo reads only the building workspace's config:

```toml
# Cargo.toml
[dependencies]
v8 = { package = "v8-coroutine-sys", git = "https://github.com/ngot/v8_coroutine_rust", tag = "v0.4.10" }
v8-coroutine = { git = "https://github.com/ngot/v8_coroutine_rust", tag = "v0.4.10" }
```

```toml
# .cargo/config.toml
[env]
RUSTY_V8_MIRROR = "https://github.com/ngot/rusty_v8/releases/download"
RUSTY_V8_MIRROR_TAG = "v158.1.0-coroutine.10"
```

rusty_v8's build script then downloads the patched archive for your target on the first build.
Linking a stock `v8` archive fails at link time (missing `v8_coroutine_*`), never silently, and `v8_coroutine::init` refuses an archive whose patch version differs from `PATCH_VERSION`.
Released targets: `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`.

## 🏷️ Versions

| This repo | rusty_v8  | V8 release              | Patch version |
| --------- | --------- | ----------------------- | ------------- |
| `v0.4.10` | `158.1.0` | `v158.1.0-coroutine.10` | 35            |
| `v0.4.9`  | `158.1.0` | `v158.1.0-coroutine.9`  | 34            |
| `v0.4.8`  | `158.1.0` | `v158.1.0-coroutine.8`  | 34            |
| `v0.4.7`  | `158.1.0` | `v158.1.0-coroutine.7`  | 33            |
| `v0.4.6`  | `158.1.0` | `v158.1.0-coroutine.6`  | 33            |
| `v0.4.5`  | `158.1.0` | `v158.1.0-coroutine.5`  | 31            |
| `v0.4.4`  | `158.1.0` | `v158.1.0-coroutine.4`  | 27            |
| `v0.4.3`  | `158.1.0` | `v158.1.0-coroutine.3`  | 27            |
| `v0.4.2`  | `158.1.0` | `v158.1.0-coroutine.2`  | 26            |
| `v0.4.1`  | `158.1.0` | `v158.1.0-coroutine.1`  | 25            |
| `v0.4.0`  | `158.1.0` | `v158.1.0-coroutine.1`  | 25            |
| `v0.3.10` | `152.2.0` | `v152.2.0-coroutine.9`  | 16            |
| `v0.3.9`  | `152.2.0` | `v152.2.0-coroutine.8`  | 16            |
| `v0.3.8`  | `152.2.0` | `v152.2.0-coroutine.7`  | 16            |
| `v0.3.7`  | `152.2.0` | `v152.2.0-coroutine.7`  | 16            |
| `v0.3.6`  | `152.2.0` | `v152.2.0-coroutine.6`  | 16            |
| `v0.3.5`  | `152.2.0` | `v152.2.0-coroutine.5`  | 14            |
| `v0.3.4`  | `152.2.0` | `v152.2.0-coroutine.4`  | 14            |
| `v0.3.3`  | `152.2.0` | `v152.2.0-coroutine.3`  | 14            |
| `v0.3.2`  | `152.2.0` | `v152.2.0-coroutine.2`  | 13            |
| `v0.3.1`  | `152.2.0` | `v152.2.0-coroutine.1`  | 13            |

A patch change is released from the fork first, then this repository bumps `RUSTY_V8_MIRROR_TAG` and `PATCH_VERSION` together and tags a new version.

## 🧪 Testing

`cargo test --release` runs every layer against the configured V8 release; CI runs it on all four targets.

## ⚖️ License

MIT, see [LICENSE](LICENSE); V8 and rusty_v8 keep their own licenses (see each crate's README).
