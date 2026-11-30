---
description: Write an object and verify its contents from an async Rust program.
---

# Embed object storage in a Rust application

Write an object and verify its contents from an async Rust program. The store
runs on your Tokio runtime and keeps the object after the process exits.

## Create the project

Use [the supported Rust toolchain](../../SUPPORT.md#platforms) and a native
build environment. The example uses the direct API and Tokio's time driver.

```sh
cargo new stored-note
cd stored-note
cargo add mikrio --no-default-features
cargo add tokio --features rt,time
```

## Write and check the object

Replace `src/main.rs` with the
[object example](../../crates/mikrio/examples/object.rs). The write returns the
ETag used to select the object for readback. Both the response body and the
store are closed while the runtime is still running.

```rust
--8<-- "crates/mikrio/examples/object.rs"
```

```sh
cargo run -- ./storage
```

A successful run prints `verified example/hello.txt` followed by the ETag. The
write requires a new key, so use a fresh store directory for another run. When
shipping the executable,
[stage its SQLite library](../building.md#deploying-rust-applications).
