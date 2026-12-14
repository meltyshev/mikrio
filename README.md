# mikrio

Embedded object storage for Rust, Python, Node.js, and C, with an optional
S3-compatible HTTP endpoint.

mikrio keeps objects in a local directory. Applications can use it directly,
start an in-process HTTP listener for an AWS SDK, or run the `mikrio` CLI.
Multiple processes on the same host can open the same store.

- Streaming reads and writes, conditional requests, checksums, and metadata.
- Multipart uploads, object copying, tagging, and paginated listings.
- Local identities and access keys, bucket policies, public access controls,
  CORS, and prefix-based lifecycle rules.
- Persistent storage with transactional metadata, guarded readers, and automatic
  reclamation of retired data.

For an existing AWS S3 bucket, use `S3Store` to [cache reads][s3-cache], pin
files for offline use, and [queue uploads][offline-upload] for delivery when you
reconnect.

Use a dedicated directory on a local filesystem. Network filesystems,
cloud-synchronized directories, and access from multiple hosts are unsupported.
See [compatibility][compatibility] for the supported S3 subset and
[support][support] for platform and runtime boundaries.

Start with [the documentation][docs], [test S3 code locally with boto3][boto3],
or store your first object in [Python][python] or [Node.js][node].

## Installation

Package and archive names:

| Interface            | Package                                  |
| -------------------- | ---------------------------------------- |
| Rust                 | `mikrio`                                 |
| Python               | `mikrio`                                 |
| Node.js / TypeScript | `@mikrio/node`                           |
| CLI                  | `mikrio-cli-<version>-<platform>.tar.gz` |
| C                    | `mikrio-c-<version>-<platform>.tar.gz`   |

Releases are distributed through
[GitHub Releases](https://github.com/meltyshev/mikrio/releases), crates.io,
PyPI, and npm. Use the matching version of each native package and its bundled
SQLite companion. The CLI and C archives must be extracted together with that
companion. The [build guide][building] covers building from source and deploying
Rust applications.

```sh
pip install mikrio
npm install @mikrio/node
cargo add mikrio
```

## Python

```python
from mikrio import Store

with Store.open(directory="./storage") as store:
    store.create_bucket(bucket="photos")

    store.put_object(bucket="photos", key="hello.txt", body=b"Hello, world!")

    result = store.get_object(bucket="photos", key="hello.txt")

    with result.body as body:
        print(body.read_all(max_bytes=1024).decode("utf-8"))
```

## Node.js

```typescript
import { Store } from "@mikrio/node";

const store = await Store.open({ directory: "./storage" });

try {
  await store.createBucket({ bucket: "photos" });

  await store.putObject({
    bucket: "photos",
    key: "hello.txt",
    body: Buffer.from("Hello, world!"),
  });
} finally {
  await store.close();
}
```

## CLI

```sh
mikrio init ./storage --bucket photos
mikrio serve ./storage --port 9000
```

The listener binds to loopback by default. Readiness output includes temporary
owner credentials; keep it private. For applications, create a principal, apply
a scoped policy, and issue a persistent access key as described in the
[operations guide][operations].

## Documentation

- [API and ownership][api]
- [S3 compatibility][compatibility]
- [Experimental S3 testing and fault scenarios][testing]
- [CLI, deployment, backup, and recovery][operations]
- [Storage architecture][storage]
- [Building and testing][building]
- [Attachment example](examples/node/attachments/README.md)
- [Contributing][contributing] and [security reporting](SECURITY.md)

Build the Rust API documentation with `cargo doc -p mikrio --no-deps`. Add
`--features s3` to include `S3Store`. Python ships type stubs and `py.typed`;
Node.js ships TypeScript declarations. The C interface is declared in
[`mikrio.h`](crates/mikrio-ffi/include/mikrio.h).

Language APIs may evolve before 1.0. The C ABI and on-disk format have
independent versioning. See [the compatibility policy][versioning].

## License

[Apache-2.0](LICENSE). Native distributions include their third-party notices.
Maintained dependencies and their upstream origins are described in
[vendor/README.md](vendor/README.md).

[docs]: https://meltyshev.github.io/mikrio/
[boto3]: https://meltyshev.github.io/mikrio/guides/boto3/
[python]: https://meltyshev.github.io/mikrio/guides/python/
[node]: https://meltyshev.github.io/mikrio/guides/node/
[s3-cache]: https://meltyshev.github.io/mikrio/guides/s3-cache/
[offline-upload]: https://meltyshev.github.io/mikrio/guides/offline-upload/
[api]: https://meltyshev.github.io/mikrio/api/
[compatibility]: https://meltyshev.github.io/mikrio/compatibility/
[testing]: https://meltyshev.github.io/mikrio/guides/testing/
[operations]: https://meltyshev.github.io/mikrio/operations/
[storage]: https://meltyshev.github.io/mikrio/storage/
[building]: https://meltyshev.github.io/mikrio/building/
[contributing]: https://meltyshev.github.io/mikrio/contributing/
[support]: https://meltyshev.github.io/mikrio/support/
[versioning]: https://meltyshev.github.io/mikrio/api/#versioning
