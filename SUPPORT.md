---
description:
  Check supported platforms, runtimes, and filesystems, and learn what to
  include in a bug report.
---

# Support

Report reproducible bugs at
[GitHub issues](https://github.com/meltyshev/mikrio/issues). Include the exact
package versions, runtime, operating system, filesystem, expected and actual
behavior, and a small reproduction. Redact credentials, signed requests, object
contents, and private paths. Use [private reporting](SECURITY.md) for security
issues.

## Platforms

The distribution targets are:

| Platform           | Rust target                 | Target filesystem |
| ------------------ | --------------------------- | ----------------- |
| macOS arm64        | `aarch64-apple-darwin`      | APFS              |
| macOS x86_64       | `x86_64-apple-darwin`       | APFS              |
| Linux glibc arm64  | `aarch64-unknown-linux-gnu` | ext4              |
| Linux glibc x86_64 | `x86_64-unknown-linux-gnu`  | ext4              |
| Windows x86_64     | `x86_64-pc-windows-msvc`    | NTFS              |

The [release checks](.github/workflows/checks.yaml) test the installed CLI, C
library, Python wheel, and Node.js packages on each target. Linux builds use
manylinux 2.28. Cross-compilation alone does not establish runtime support.

The runtime matrix covers standard CPython 3.13, 3.14, and 3.15. For Node.js 22,
24, and 26, the minimum versions are 22.23.4, 24.22.1, and 26.12.1,
respectively. Rust manifests require 1.96 or newer. The contributor toolchain is
pinned in `rust-toolchain.toml`.

Free-threaded Python, subinterpreters, PyPy, alternative JavaScript runtimes,
musl, mobile systems, and a browser-hosted engine are outside this matrix.
Package metadata may describe a broader binary compatibility floor than the
runtimes exercised for a release.

Use local storage on one host. Network shares, cloud-synchronized directories,
and concurrent access from different hosts are unsupported. Successful opening
does not certify the filesystem or provide a full integrity scan.

## S3 testing preview

The [S3 testing APIs](docs/guides/testing.md) and private CLI protocol are
experimental. [Python](docs/guides/testing-python.md),
[Node.js](docs/guides/testing-node.md), and [Rust](docs/guides/testing-rust.md)
can start a fixture in the test process. Other languages, including C, can start
the [CLI](docs/guides/testing-cli.md) as a child process.

The following SDK versions passed the local S3 tests on macOS arm64. The
examples show how to use each client with a test runner or transfer helper.
Results apply only to the client versions and operations tested.

| Client                 | Version    | Example                               |
| ---------------------- | ---------- | ------------------------------------- |
| boto3 and botocore     | 1.44.18    | pytest 9.2.0, pytest-xdist 3.8.0      |
| AWS SDK for JavaScript | 3.1185.0   | Node.js 26, Vitest 5.1.2, Jest 30.5.2 |
| aws-sdk-s3             | 1.164.0    | Tokio                                 |
| AWS SDK for Go v2      | s3 1.117.1 | `t.Cleanup`                           |
| AWS SDK for Java       | 2.60.0     | JUnit 5.14.5                          |
| AWSSDK.S3              | 4.1.4      | xUnit 4.0.3 and TransferUtility       |

- The [JUnit extension](tests/sdk/java/src/test/java/S3Extension.java) starts a
  fixture for each
  [test invocation](tests/sdk/java/src/test/java/UploadTest.java).
- The [xUnit example](tests/sdk/dotnet/UploadTests.cs) uses a multipart upload.
- The [browser example](tests/sdk/browser/upload.mjs) covers CORS, presigned PUT
  and GET, and signed form POST with Playwright 1.65.2 and Chromium
  159.0.8154.6.
- The [AWS CLI examples](tests/sdk/test_aws_cli.py) cover `s3api` object and
  bucket commands and `s3 cp` uploads and downloads with AWS CLI 2.42.5.

## Maintenance

The current release line receives best-effort maintenance, prioritizing
data-loss and security fixes. There is no LTS, response-time, availability, or
older-line backport commitment. Before 1.0, language API changes are documented
in release notes. Storage upgrades follow the separate
[migration policy](docs/storage.md#format-and-migration).
