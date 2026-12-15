---
description: Retry a failed upload with the AWS SDK for Rust on a Tokio runtime.
---

# Test S3 retries in Rust

Retry a failed upload with the AWS SDK for Rust on a Tokio runtime. The
experimental `testing` feature of `mikrio` includes the HTTP listener. Your
application supplies the SDK.

## Prepare the example

Use the [supported Rust toolchain](../../SUPPORT.md#platforms). The
[example project](../../tests/sdk/rust/Cargo.toml) enables `testing` and
includes Tokio, the SDK, and its HTTP transport. Fetch the dependencies from the
repository root.

```sh
cd tests/sdk/rust
cargo fetch --locked
```

## Test the upload

The [upload example](../../tests/sdk/rust/examples/upload.rs) creates the
`photos` bucket and configures the client from `fixture.connection()`. One
attempt per call lets the test check the first `SlowDown` error before retrying.

```rust
--8<-- "tests/sdk/rust/examples/upload.rs"
```

## Run the example

```sh
cargo run --locked --offline --example upload
```

A successful run exits with status 0. The example checks the downloaded bytes
and drops the client before closing the fixture. Keep the runtime alive until
`close().await` finishes. If you move the executable,
[include its SQLite library](../building.md#deploying-rust-applications).

## Use the fixture in your project

From your project's directory, add mikrio as a development dependency.

```sh
cargo add --dev mikrio --features testing
```

See [S3 failure scenarios](testing.md) for multipart uploads and lost replies.
