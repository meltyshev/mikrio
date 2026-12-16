# Changelog

## 0.2.0

- `S3Store` [caches reads](docs/guides/s3-cache.md) from an AWS S3 bucket and
  lets applications pin objects for offline use. Existing S3 clients can use the
  same cache through [`mikrio s3 run`](docs/operations.md#s3-connections).
- [Write-back mode](docs/guides/offline-upload.md) queues uploads to new keys
  even when offline. A successful write saves the object locally. The receipt
  shows `Confirmed` once a [delivery worker](docs/operations.md#delivery-worker)
  uploads it to S3.
- The checksum algorithm and type in
  [`MultipartUploadSummary`](docs/api.md#write-through) are now optional because
  S3 can omit either field. Local uploads still report both.
- Rust, Python, Node.js, and the CLI now offer
  [experimental S3 test fixtures](docs/guides/testing.md). Each test gets its
  own endpoint and can reject or delay requests, simulate a lost reply after a
  successful write, and check which requests reached the listener.
- Disposable fixtures accept signed chunks up to 128 KiB. Ordinary listeners
  retain the 64 KiB limit.

See [support](SUPPORT.md) for tested platforms and limits.

## 0.1.3

- The HTTP listener rejects object writes and deletes with `If-Modified-Since`
  or `If-Unmodified-Since` before making any changes.
- Node.js uploads fail if `Symbol.asyncIterator` returns `undefined`, preserving
  the existing object or uploaded part.
- Node.js `deleteObjects` reads each input once and processes the array by
  index, even when it has a custom iterator.
- Python `put_object` accepts metadata mappings returned by `get_object` and
  `head_object`.
- Python `CorsRule` rejects a single string in place of a list of origins,
  methods, or headers.
- Python uploads release the current `memoryview` before closing the iterator.
  The `upload_part` type hints include `bytearray` and `memoryview` chunks.
- Object and multipart upload listings skip redundant SQLite queries on the last
  page. Multipart upload listings build markers only for truncated pages.
- `read_all` reuses a single buffer across chunks.
- The [documentation](https://meltyshev.github.io/mikrio/) includes quickstarts
  and guides for using S3 clients with mikrio.

## 0.1.2

- Node.js uploads read each iterator result field once. If a buffer detaches
  before its bytes are consumed, the upload fails and preserves the existing
  object.
- Node.js operations honor cancellation even when another listener stops the
  abort event from propagating.
- Object expiration and cleanup of incomplete multipart uploads use the shortest
  matching retention period, even when a longer deadline is out of range.
- Maintenance skips SQLite writes for sweeps that remain empty.

## 0.1.1

- Node.js and TypeScript applications use `@mikrio/node` with matching native
  packages for each supported platform.

## 0.1.0

Initial release.

- Embedded object storage for Rust, Python, Node.js, and C.
- Optional authenticated S3-compatible HTTP listeners and a standalone CLI.
- Streaming objects, multipart uploads, copying, checksums, metadata, tagging,
  pagination, and conditional requests.
- Local principals, access keys, policies, public access controls, CORS, and
  prefix-based lifecycle rules.
- Transactional metadata, concurrent local access, automatic reclamation, and
  offline backup and recovery procedures.

Language APIs may change before 1.0. C ABI major 1 and storage format 1 are
versioned independently. See [support](SUPPORT.md) for tested platforms and
limits.
