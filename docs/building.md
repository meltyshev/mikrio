---
description:
  Build mikrio from source, preview the documentation, and run the tests for the
  interface you change.
---

# Building and testing

Run commands from the repository root. Use the Rust toolchain in
`rust-toolchain.toml`, Python from `.python-version`, and Node.js from
`.node-version`. The root `package.json` pins pnpm, and
`packages/python/pyproject.toml` pins uv. Python build and development
dependencies are locked in `packages/python/uv.lock`. A C compiler and the
platform SDK are required for native builds. End users of wheels and native npm
packages do not need Rust.

Run the checks for the part of mikrio you change. For repository layout, coding
conventions, and pull requests, see [Contributing](../CONTRIBUTING.md).

## Setup

```sh
rustup show
python3 -m tools.version check
python3 -m tools.dependencies
pnpm install --frozen-lockfile
uv sync --project packages/python --locked --group build \
  --no-install-project --no-build
```

Use `--offline` with Cargo, pnpm, and uv only after the corresponding locked
inputs are cached. The workspace disables npm lifecycle scripts. Native npm
packages are intentionally excluded from source-workspace dependency resolution;
the installed-package tests select locally built archives explicitly.

## Preview the documentation

From the repository root, build the static site and serve it locally. Open the
loopback URL printed by Astro.

```sh
pnpm install --frozen-lockfile
pnpm docs:build
pnpm docs:preview
```

The build renders the Markdown in `docs/` and includes the tested examples in
the guides. Links to files in `examples/` also make them available for download.
After an edit, rebuild to refresh `.cache/docs-site/`, including the search
index.

## C and C++ checks

```sh
for source in tests/ffi/*.c examples/c/store_info.c; do
  cc -std=c11 -Wall -Wextra -Werror -pthread -fsyntax-only \
    -I crates/mikrio-ffi/include "$source"
done
c++ -std=c++20 -Wall -Wextra -Werror -pthread -fsyntax-only \
  -I crates/mikrio-ffi/include tests/ffi/layout.cpp
```

These commands check the public header with Unix compilers. Run the
[installed consumer tests](#installed-consumers) to verify linking and runtime
behavior against a built C distribution.

The C administration harness also has subprocess protocol tests. Each native job
runs them before compiling the distributions so pipe failures surface early.

```sh
python3 -m unittest discover -s tests/ffi
```

## Rust and schema tests

```sh
cargo fmt -- --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo clippy -p mikrio --no-default-features --locked \
  --all-targets -- -D warnings
cargo clippy -p mikrio-http --locked --all-targets -- -D warnings
cargo clippy -p mikrio-http --locked --features testing \
  --all-targets -- -D warnings
cargo test --workspace --locked -- --test-threads=1
cargo test -p mikrio --no-default-features --locked -- --test-threads=1
RUSTFLAGS="--cfg fuzzing" cargo check \
  --manifest-path fuzz/Cargo.toml --locked --bins
RUSTDOCFLAGS="-D warnings" cargo doc -p mikrio --locked --no-deps
RUSTDOCFLAGS="-D warnings" cargo doc -p mikrio \
  --no-default-features --locked --no-deps
python3 schema/verify.py
python3 -m unittest discover -s tools/tests
```

Set `PYO3_PYTHON` to the Python interpreter used for native binding builds when
it is not the default interpreter. On Unix, extension-module builds may also
need `PYO3_BUILD_EXTENSION_MODULE=1`; the Python extension is exercised through
its installed wheel rather than the default Rust test target.

Tests use temporary stores, child processes, and loopback sockets. Run them in
an environment that permits those operations. Deliberately ignored Rust entries
include subprocess fixture servers and large or resource-constrained workloads;
they are not ordinary standalone tests. The default test command does not cover
power loss, full-capacity workloads, or every supported platform.

`CARGO_INCREMENTAL=0` and `CARGO_PROFILE_DEV_DEBUG=0` reduce development disk
use. CI type-checks the parser fuzz targets in `fuzz/fuzz_targets/`. Seed inputs
for fuzz runs live in `fuzz/corpus/`.

## Python, TypeScript, and Markdown checks

The `typescript-compiler` alias runs TypeScript 7 for builds and type checks.
The lint toolchain uses TypeScript 6 to satisfy the `typescript-eslint` peer
dependency.

```sh
uv run --project packages/python --no-sync python -m ruff check \
  tools schema packages/python examples/python examples/browser-upload tests
uv run --project packages/python --no-sync python -m ruff format --check \
  tools schema packages/python examples/python examples/browser-upload tests
uv run --project packages/python --no-sync python -m mypy --strict tools schema
pnpm --dir tests/sdk/node install --frozen-lockfile
node node_modules/typescript-compiler/bin/tsc -p packages/node/tsconfig.json
node node_modules/typescript-compiler/bin/tsc \
  -p packages/node/tsconfig.test.json --noEmit
node node_modules/typescript-compiler/bin/tsc \
  -p examples/node/attachments/tsconfig.json --noEmit
node node_modules/typescript-compiler/bin/tsc -p tests/sdk/node/tsconfig.json
pnpm exec eslint \
  packages/node/src packages/node/tests \
  examples/node/attachments/src examples/node/attachments/tests \
  tests/sdk/node/src --max-warnings 0
pnpm exec prettier --check \
  '.github/**/*.yaml' .github/renovate.json .prettierrc.json \
  package.json pnpm-workspace.yaml eslint.config.mjs \
  'tests/sdk/{browser,jest,vitest}/*.{mjs,json}' \
  'tests/sdk/{browser,jest,vitest}/pnpm-workspace.yaml' \
  'tools/docs/*.mjs' 'tools/docs/src/*.{ts,css}' \
  'examples/node/*.mjs' 'examples/scenarios/*.json' \
  examples/browser-upload/upload.html \
  'packages/*/*.json' 'examples/**/package.json' 'examples/**/tsconfig.json' \
  tests/sdk/qualification.json 'tests/sdk/node/*.json' \
  tests/sdk/node/pnpm-workspace.yaml \
  packages/node/src packages/node/tests \
  examples/node/attachments/src examples/node/attachments/tests \
  tests/sdk/node/src
pnpm exec prettier --check \
  '*.md' '.github/*.md' 'docs/**/*.md' \
  'crates/*/README.md' 'packages/*/README.md' \
  'examples/**/README.md' 'vendor/**/*.md'
```

## Native distributions

Build the package for the interface you changed. The build tool includes the
matching SQLite companion and checks the archive contents.

```sh
python3 -m tools.build cli
python3 -m tools.build ffi
python3 -m tools.build node
uv run --project packages/python --no-sync python -m tools.build python
uv run --project packages/python --no-sync python -m tools.build sdist
python3 -m tools.build rust
```

Outputs go to `dist/`; `--output` selects another directory. `--target` accepts
the five triples in the [support guide](../SUPPORT.md#platforms). The
appropriate linker, SDK, and target toolchain must be installed; specifying a
target does not provision a cross-compiler or establish native execution.

On Windows, the C packager builds a Rust static library and uses MSVC to link
`mikrio.dll` and its import library from the declarations in `mikrio.h`. This
keeps dependency functions out of the public interface. The packager checks the
final DLL export names against the header, ignoring alias annotations.
Mismatches report the export table and missing or unexpected symbols.

For changes to Linux packaging, build wheels in the target manylinux environment
and pass its tag with `--compatibility`. For changes to the Node.js package,
install the contributor dependencies before building. Use the
[installed consumer tests](#installed-consumers) to exercise your local
archives.

For a complete local Windows check, use the pinned tool versions listed above
and an x64 MSVC developer shell with `cl`, `link`, and `dumpbin` on `PATH`. Run
from the repository root with an empty output directory:

```powershell
rustup show
uv run --no-project python -m unittest discover -s tests/ffi
pnpm install --frozen-lockfile
uv sync --project packages/python --locked --group build `
  --no-install-project --no-build
uv run --project packages/python --no-sync python -m tools.build_release `
  native --target windows-x86_64 --output dist/windows
```

This builds CLI, C, Node.js, and Python archives and tests their installed
contents.

Verify the maintained S3 templates with
`python3 -m tools.regenerate_s3s --check`. Omit `--check` to regenerate the
patched operations and COPY result declarations from
`vendor/s3s-0.17.0/codegen/` after changing their templates.

## Installed consumers

The Node lifecycle tests close owned stores, bodies, and helper processes after
each case. Their directories belong to the parent consumer harness, which
removes them after Node exits. Canceled acquisition can reject before its native
cleanup finishes, so per-test directory removal cannot establish that those
files are no longer open.

```sh
release_version=$(python3 -m tools.version show)
uv run --project packages/python --no-sync python -m tools.test_bindings \
  python "dist/mikrio-$release_version-cp312-abi3-macosx_11_0_arm64.whl"
python3 -m tools.test_bindings node \
  "dist/mikrio-node-$release_version.tgz" \
  --native "dist/mikrio-node-darwin-arm64-$release_version.tgz"
python3 -m tools.test_bindings attachments \
  "dist/mikrio-node-$release_version.tgz" \
  --native "dist/mikrio-node-darwin-arm64-$release_version.tgz"
python3 -m tools.test_ffi "dist/mikrio-c-$release_version-macos-arm64.tar.gz"
python3 -m tools.test_rust dist
```

Use the actual filenames produced for the selected target. These commands
install local archives into an isolated temporary consumer and run the ordinary
package tests outside the checkout. `--test` selects a specific test file. Add
`--probes` to the Python or Node.js command to compile and exercise the stream
and diagnostic test extensions. Those extensions are test-only artifacts.

The Python and Node.js consumers first exercise S3 fixtures without an SDK or
test framework. After preparing the [SDK tests](#sdk-tests), add `--sdk` to
install the optional dependencies offline and run signed requests. Python also
checks the pytest plugin and installed stubs. Node.js checks the installed
declarations, ES modules, and CommonJS.

The C consumer suite exercises absolute and relative store paths. Returned
directories must be absolute and refer to the same filesystem identity because
canonical paths can resolve aliases and use extended Windows path syntax.

The Rust consumer extracts the source archives and substitutes them for the
registry dependencies. It verifies the selected third-party dependencies against
`Cargo.lock` before compilation, builds with `--locked`, then runs a relocated
executable with its SQLite companion.

## SDK tests

Install the independently locked SDK inputs, then run the owned fixture:

```sh
uv sync --project tests/sdk/python --locked --no-install-project --no-build
pnpm --dir tests/sdk/node install --frozen-lockfile
uv run --project tests/sdk/python --no-sync python -m tools.test_sdk testing
uv run --project tests/sdk/python --no-sync python -m tools.test_sdk stdio
uv run --project tests/sdk/python --no-sync python -m tools.test_sdk storage
uv run --project tests/sdk/python --no-sync python -m tools.test_sdk integrity
uv run --project tests/sdk/python --no-sync python -m tools.test_sdk phases
uv run --project tests/sdk/python --no-sync python -m tools.test_sdk \
  listener --release --suite multipart --suite post --suite transfers
```

The runner builds the fixture, starts an owned loopback server, executes Python
and JavaScript clients, and checks that the server shuts down cleanly. Fixture
credentials are synthetic and temporary. These tests do not contact AWS.

The `testing` suite connects boto3 to two independent Rust fixtures. The `stdio`
suite exercises conditional writes, retries, cancellation, and multipart uploads
through the CLI. It also runs the
[upload example](../examples/python/retry_upload.py) with `mikrio test run`.

The SDK transport and response-loss fixtures have independent unit tests:

```sh
for suite in fixtures http_loss request_defaults transfer_sources; do
  uv run --project tests/sdk/python --no-sync python -m unittest discover \
    -s tests/sdk -p "test_$suite.py"
done
node --test \
  tests/sdk/node/dist/reporter.test.mjs \
  tests/sdk/node/dist/request-defaults.test.mjs \
  tests/sdk/node/dist/transfer-sources.test.mjs
```

With the Go version from `tests/sdk/go/go.mod` installed, add `--go go` to the
listener command for the locked Go SDK suite, or to `tools.test_ffi` for the
independent cgo consumer. Go integration tests supplement the supported language
packages; mikrio has no Go registry package. The SDK module uses `go.mod` and
`go.sum` with read-only resolution. CI runs both Go integrations with the exact
module toolchain and `GOTOOLCHAIN=local`, which prevents automatic toolchain
replacement.

### Embedded S3

Install the [SDK inputs](#sdk-tests), then run the S3 store tests.

```sh
cargo test --locked -p mikrio-core --features s3,testing --lib -- \
  connection::s3:: metadata::tests::cache interrupted_s3_creation \
  --test-threads=1
cargo test --locked -p mikrio-cli --test cli -- --test-threads=1
cargo test --locked -p mikrio --no-default-features --features s3 --test s3
cargo test --locked -p mikrio --features s3,testing --test s3 -- \
  --test-threads=1
uv run --project tests/sdk/python --no-sync python -m tools.test_sdk \
  embedded --release
```

The `embedded` suite runs boto3 and the AWS SDK for JavaScript through
in-process clients and `mikrio s3 run`. It checks cache reuse, multipart
uploads, offline reads, and delivery against a local test server with temporary
credentials. The `s3-fixture` feature is only used for tests. These checks do
not contact AWS.

### S3 fixture tests

Use Node.js 26 and the Go version in `tests/sdk/go/go.mod`. Complete
[setup](#setup) and install the SDK inputs above. Prepare the Rust and Go
clients and [build the packages](#native-distributions) in an empty `dist/`
before disabling external networking.

```sh
export GOTOOLCHAIN=local
cargo fetch --locked
cargo fetch --manifest-path tests/sdk/rust/Cargo.toml --locked
cargo-deny --locked check
cargo-deny --locked --manifest-path fuzz/Cargo.toml check
cargo-deny --locked --manifest-path tests/sdk/rust/Cargo.toml check
rustfmt --edition 2024 --check tests/sdk/performance/listener.rs
cargo fmt --manifest-path tests/sdk/rust/Cargo.toml -- --check
cargo clippy --manifest-path tests/sdk/rust/Cargo.toml --locked \
  --all-targets -- -D warnings
cargo test --manifest-path tests/sdk/rust/Cargo.toml --locked
unformatted=$(gofmt -l tests/sdk/go)
test -z "$unformatted"
(cd tests/sdk/go && go mod download && go mod verify && \
  go vet -mod=readonly -tags=preview ./...)
uv run --project packages/python --no-sync python -m tools.build python
python3 -m tools.build node
python3 -m tools.build cli
```

Run the following with only loopback networking available. CI uses a Linux
network namespace or a macOS sandbox. Each suite needs a fresh results
directory. The clients use the same [scenarios](guides/testing.md) over the
private pipes and through the embedded APIs. They compare HTTP attempts and read
the resulting objects through S3.

Set `MIKRIO_PREVIEW_LONG=1` before starting to include real expiry, parallel Go
tests, Python subprocesses, and 100 sequential fixtures. For this longer run on
Linux x86_64 and macOS arm64, also prepare the
[framework and browser consumers](#framework-and-browser-consumers) before
disabling external networking.

```sh
export MIKRIO_PREVIEW_RESULTS=$(mktemp -d)
version=$(python3 -m tools.version show)
cargo run --locked --offline --manifest-path tests/sdk/rust/Cargo.toml \
  --example upload
for suite in testing stdio preview; do
  tests/sdk/python/.venv/bin/python -m tools.test_sdk "$suite" --offline
done
packages/python/.venv/bin/python -m tools.test_bindings python dist/*.whl \
  --test test_testing.py --sdk
python3 -m tools.test_bindings node "dist/mikrio-node-$version.tgz" \
  --native dist/mikrio-node-*-*-"$version".tgz --test testing.test.mjs --sdk
```

Run any required additional consumers in the same results directory. Then check
the CLI archive and validate the combined report.

```sh
python3 -m tools.qualification "$MIKRIO_PREVIEW_RESULTS" \
  --shared-cli dist/mikrio-cli-*.tar.gz > preview.json
```

The validator requires one passing result for each selected case. Share only the
validated report. Private control messages and SDK errors can contain
credentials and object data.

### Framework and browser consumers

Install Temurin 21.0.13.1+2, Gradle 9.9.3, .NET SDK 10.0.405, and the official
AWS CLI 2.42.5 bundle. Check the
[archive digests](../.github/actions/setup-clients/action.yaml). Gradle and
NuGet verify locked dependencies and artifact hashes.

Audit each JavaScript project before installing it. The
[Jest test project](../tests/sdk/jest/pnpm-workspace.yaml) lists temporary
exceptions for `glob` and `minimatch` because the fixes require incompatible
major versions. Keep the upstream version ranges and require a passing audit.

```sh
python3 -m tools.client_dependencies
pnpm --dir tests/sdk/browser audit
pnpm --dir tests/sdk/vitest audit
pnpm --dir tests/sdk/jest audit
```

Once the checks pass, install each project from its own lockfile.

```sh
uv sync --project tests/sdk/pytest --locked --no-install-project --no-build
for project in vitest jest browser; do
  pnpm --dir "tests/sdk/$project" install --frozen-lockfile --ignore-scripts
done
pnpm --dir tests/sdk/browser exec playwright install --only-shell chromium
gradle --no-daemon -p tests/sdk/java consumer
(cd tests/sdk/dotnet && dotnet restore --locked-mode && \
  dotnet build --configuration Release --no-restore)
dotnet format tests/sdk/dotnet --no-restore --verify-no-changes
```

With `MIKRIO_PREVIEW_LONG=1` and only loopback networking available, run these
commands before validating the [fixture tests](#s3-fixture-tests). Each client
or recipe can also run separately in a fresh results directory.

```sh
work=$(mktemp -d)
tar -xzf dist/mikrio-cli-*.tar.gz -C "$work"
for client in java dotnet aws-cli; do
  tests/sdk/python/.venv/bin/python -m tools.test_sdk "$client" \
    --cli "$work"/mikrio-cli-*/mikrio
done
version=$(python3 -m tools.version show)
packages/python/.venv/bin/python -m tools.test_bindings python dist/*.whl \
  --recipe pytest --recipe pytest-xdist
python3 -m tools.test_bindings node "dist/mikrio-node-$version.tgz" \
  --native dist/mikrio-node-*-*-"$version".tgz --recipe vitest --recipe jest
python3 -m tools.test_bindings attachments "dist/mikrio-node-$version.tgz" \
  --native dist/mikrio-node-*-*-"$version".tgz \
  --recipe browser --recipe late-upload
```

Chromium checks CORS preflights and presigned PUT and GET on a disposable
fixture. The signed form POST uses the attachment application's ordinary
listener and application key. The separate late upload test waits for real URL
expiry. The AWS CLI tests report `s3api` and `s3 cp` separately.

### Measure fixture overhead

Use a GitHub-hosted Ubuntu 24.04 x86_64 runner, a full checkout containing
baseline commit `94f4f05`, and the wheel and CLI archive from the same build.
Run the measurements separately from the functional tests.

```sh
work=$(mktemp -d)
tar -xzf dist/mikrio-cli-*.tar.gz -C "$work"
python="$PWD/tests/sdk/python/.venv/bin/python"
uv pip install --python "$python" --no-index --no-deps dist/*.whl
python3 -m tools.measure_preview --python "$python" \
  --cli "$work"/mikrio-cli-*/mikrio --output "$work/performance.json"
```

The report covers 100 startup and shutdown cycles, peak RSS for 16 MiB and 256
MiB streams, and five paired throughput runs. Each run compares the baseline and
candidate release builds using 1,000 signed PUTs per listener. A signed GET
after each PUT verifies the 64 KiB payload.

The 95th percentile for startup must stay below 500 ms for a warm embedded
fixture and 2 seconds for the CLI. Check for growing resource counts, an RSS
increase of 32 MiB or more, and a median throughput regression above 5%. Keep
failed measurements for investigation. In GitHub Actions, download the
`preview-performance` artifact and compare the five pairs in `performance.json`.

## Deploying Rust applications

Cargo's build output includes `libmikrio_sqlite3.dylib`, `libmikrio_sqlite3.so`,
or `mikrio_sqlite3.dll`. An executable deployed outside Cargo must retain that
companion. On Unix, give the application a relative loader path in `build.rs`:

```rust
fn main() {
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => println!("cargo:rustc-link-arg=-Wl,-rpath,@loader_path"),
        Ok("linux") => println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN"),
        _ => {}
    }
}
```

Stage a compiled executable with the matching companion using
`python3 -m tools.native_runtime PATH_TO_EXECUTABLE OUTPUT_EXECUTABLE`. Verify
the staged application after moving it outside the build tree and without loader
environment overrides.
