---
description:
  Open local and S3 stores, manage response bodies and listeners, and handle
  cancellation and storage errors in Rust, Python, Node.js, and C.
---

# API and ownership

Rust, Python, Node.js, and C use the same storage engine. Use `Store` for local
buckets or [`S3Store`](#embedded-s3) to work with an existing AWS S3 bucket.
Both support direct calls and an optional HTTP listener.

## Interfaces

| Language | Package or header | I/O model                           |
| -------- | ----------------- | ----------------------------------- |
| Rust     | `mikrio`          | Async on the caller's Tokio runtime |
| Python   | `mikrio`          | Synchronous with context managers   |
| Node.js  | `@mikrio/node`    | Promises and `AbortSignal`          |
| C        | `mikrio.h`        | Synchronous with owned handles      |

Rust inputs use builders with private fields. Python operations use keyword-only
arguments and return typed attribute objects. Node.js uses an input object
followed by optional call options, for example
`store.getObject(input, { signal })`. Methods use snake_case in Rust/Python and
camelCase in Node.js.

The Rust crate documentation, Python
[type stubs](../packages/python/mikrio/__init__.pyi), Node.js
[exports](../packages/node/src/index.cts), and C
[header](../crates/mikrio-ffi/include/mikrio.h) define the complete signatures.
The [operation list](compatibility.md#operations) describes shared semantics.

For a disposable store with a private S3 endpoint and fault rules, see
[S3 testing](guides/testing.md).

## Opening and closing

`Store.open` creates a missing or empty managed directory and reopens a valid
existing store. An unrelated nonempty directory, unsupported format, or invalid
store is preserved and rejected. Set `create_if_missing` / `createIfMissing` to
false when initialization is not allowed. Opening may recover interrupted work
and resume maintenance; it is not read-only inspection.

A new local store defaults to `us-east-1`. An explicitly supplied region must
match an existing store. Relative directories are resolved when opened. Use
UTF-8 paths for portable bindings. Multiple independent connections and
processes on the same host can access the same local directory.

Opening does not start a listener. On a local store, `store.listen()` returns an
owned server after binding succeeds. It defaults to `127.0.0.1` and an
OS-assigned port. Server properties expose the actual endpoint, persisted
region, and listener credentials. An optional `public_endpoint` /
`publicEndpoint` supplies the external origin for generated object URLs behind a
proxy; it does not change signing or enable TLS.

Close bodies, listeners, and stores explicitly. Closing a listener leaves direct
store access available. Closing a store closes the work and resources attached
to that connection; independent opens remain usable. Rust `Store::clone()`
shares one connection, including its close lifetime.

Closing is idempotent and has no implicit timeout. A failed close retains
ownership and can be retried. Keep the caller's Tokio runtime alive through Rust
close; enable its time driver, and its I/O driver when using HTTP. Report
secondary close failures without losing the original operation error. Finalizers
and Rust `Drop` provide fallback cleanup without confirming completed shutdown.

Do not transfer native handles between processes. Use spawn/exec or initialize
after a safe pre-initialization fork. Fork-without-exec after initialization is
unsupported, including a fresh open through inherited runtime state.

## Bodies, cancellation, and errors

Object bodies are bounded streams. A response owns its selected object
generation and remains valid while a concurrent write replaces or deletes that
key. Consume or explicitly close the body to release its resources. `read_all` /
`readAll` requires a bound; it is not an unbounded convenience read.

Outputs are detached values. Changing a returned map, date, or credential object
does not modify storage. Missing optional inputs are distinct from zero, empty
strings, or empty collections. Node.js accepts omission and `undefined` for
optional fields; `null` is rejected unless a field explicitly permits it.

Storage errors carry a stable error code and, for mutations, an outcome
describing whether the operation committed, did not commit, or has an unknown
result. Cancellation or a lost response can race publication. Inspect the
outcome and reconcile uncertain writes instead of automatically retrying them.
An ETag or payload digest is not a unique identifier for a write attempt.

Batch deletion has per-entry results and is not an all-or-nothing transaction.
Interrupted batches retain indexed progress where available. Releasing a wrapper
does not prove that native work has stopped.

## Embedded S3

`S3Store.open` creates or reopens a
[private directory](storage.md#s3-directories) for one existing general purpose
bucket. Supply the bucket name, region, and 12-digit bucket owner account ID on
every open. Check `store.info` for the bucket, limits, write mode, and offline
setting.

Opening the directory does not contact S3. The first request to S3 resolves
credentials through the AWS credential provider chain. Set `profile` to select a
profile for that connection.

Use the [supported operations](compatibility.md#s3-store) directly or pass an
embedded client to existing SDK code. Both clients sign requests in process and
use one attempt per request. Leave the endpoint, credentials, and request
handler intact.

- In Python, `store.boto3_client()` returns a client owned by the store. Use
  [classic boto3](guides/s3-cache.md) without `awscrt`.
- In [Node.js](guides/offline-upload.md), pass `store.clientConfig()` to each
  new `S3Client`. Destroy the client before closing the store. Byte counts and
  delivery summary counts use `bigint`.
- In Rust, enable the `s3` feature and Tokio's I/O and time drivers. Pass
  `S3OpenOptions` to `S3Store::open`. The listener also needs `http`.
- In C, set `struct_size` on `mikrio_v1_s3_open_options_t` and call
  `mikrio_v1_s3_store_open`. Use the `mikrio_v1_s3_store_*` functions.

For a separate process, call `listen` or use the
[CLI](operations.md#s3-connections). The S3 listener accepts only loopback
connections. When constructing a JavaScript SDK client for a listener, copy
`listener.credentials.accessKeyId` and `listener.credentials.secretAccessKey`
into a new credentials object. The secret is a getter, so spreading the listener
credentials omits it.

For embedded clients and HTTP listeners, CreateMultipartUpload, ListParts, and
CompleteMultipartUpload return `InvalidArgument` for keys that XML 1.0 cannot
represent. The check runs before any upload state changes.

ListObjectsV2 and ListMultipartUploads use `EncodingType=url` for the whole page
if XML cannot represent a key, prefix, delimiter, or key marker. When the
JavaScript SDK reports this encoding, call `decodeURIComponent` once per key.
Upload ID markers stay literal and must be valid XML text. Native calls preserve
the original keys.

### Freshness and retention

Read the GET body to the end to cache an eligible response. Online reads can
reuse a full response or the same byte range. Conditions other than a single
exact `If-Match` bypass the cache. HEAD and LIST normally go to S3.

Choose `freshness` for each online connection.

- `Strict` (default) checks with S3 before reusing bytes. A failed check never
  authorizes a stale read.
- `Ttl` allows reuse for up to `ttl_seconds` / `ttlSeconds` after validation.
  Supply a positive integer. Hits do not extend the interval. Reopening requires
  validation again.
- `Immutable` allows reuse across opens. Reserve it for keys you never change,
  delete, or reuse.

Both relaxed policies can miss changes and revoked permissions. Responses with
expiry, restrictive cache directives, or tag counts can still require
validation. See [cache requirements](compatibility.md#s3-store).

`pin_object` validates and protects a complete snapshot online, even with a
relaxed policy. It returns `DeliveryConflict` while a delivery for that key is
unresolved. A failed refresh preserves the previous pin. Online reads still
follow the freshness policy. `unpin_object` releases the snapshot for eviction.
`evict_object` and `clear_cache` skip pins and leave S3 objects untouched.

Use `get_cache_stats` / `getCacheStats` to compare local and remote bytes.
Storage totals cover the directory. Requests, validations, bytes read,
evictions, and bypasses count activity on this connection.

### Write-through

By default (`WriteThrough`), PUT, DELETE, and multipart operations go to S3. Use
this mode for mutable keys and when other clients must see a successful write
immediately. Supply `content_length` / `contentLength` for streamed PUTs and
parts. The native APIs infer it for byte buffers.

When listing multipart uploads, S3 can omit the checksum algorithm, checksum
type, or both. Check each field of `MultipartUploadSummary` independently. Rust
returns an `Option` for each field. Missing values are `None` in Python and
`undefined` in Node.js. C returns a `{NULL, 0}` span for a missing field. Local
uploads always report both fields.

S3 evaluates write conditions even when the cache is full. A successful write
retires the previous cached response, leaving any pin intact. The next eligible
GET can fill the cache. If the outcome is `Unknown`, check S3 before retrying.
Repeating the request can create another version or overwrite a concurrent
write.

### Explicit delivery

Use `enqueue_object` / `enqueueObject` to queue an individual upload in either
write mode. The receipt confirms durable local storage. A running worker can
start sending the object immediately. In `WriteThrough` mode, ordinary GET,
HEAD, and LIST requests continue to describe the objects in S3.

Use a new key in a dedicated prefix. Keep other writers, deletes, expiration,
and key reuse out of that prefix. The worker creates objects conditionally and
uses the reserved `mikrio-delivery-token` metadata field to identify a write
after a lost reply. Copying that field to another object can defeat
verification.

To queue a note in Python, use an open `S3Store`.

```python
note = b"North ridge"
receipt = store.enqueue_object(
    bucket=store.info.bucket,
    key="accepted/north/4216.txt",
    delivery_id="north-4216",
    body=note,
    content_length=len(note),
    content_type="text/plain",
)
print(receipt.delivery_id, receipt.state, receipt.sha256)
```

Supply the exact byte length, even for buffers. The limit is 5 TiB, subject to
[available space](storage.md#s3-directories). Omit tags, write conditions, and
the reserved field. Use ASCII metadata values. mikrio trims surrounding spaces
from metadata values and representation headers. Receipt SHA-256 values use
lowercase hex. Request checksums use base64.

Choose a case-sensitive ID of 1 to 128 ASCII letters, digits, underscores, or
hyphens. The `mikrio-` prefix is reserved. Keep the source until acceptance
succeeds. After a lost reply, repeat the same ID, key, bytes, and headers to get
the current receipt. Changing the submission or using another ID for the same
key returns `DeliveryConflict`. The ID and key stay reserved for delivery after
confirmation or discard.

### Write-back and offline access

Choose `write_mode="WriteBack"` / `writeMode: "WriteBack"` when creating a
directory to [queue ordinary SDK uploads](guides/offline-upload.md). Supply the
same mode on every open. A successful PUT or multipart completion means mikrio
has saved the object locally. The same key restrictions as
[explicit delivery](#explicit-delivery) apply. Check for `Confirmed` before
relying on a direct S3 read.

Native results include `delivery_id` and `delivery_state` (`deliveryId` and
`deliveryState` in Node.js). SDKs may hide the corresponding
`x-mikrio-delivery-id` and `x-mikrio-delivery-state` headers. After a lost
reply, look up the receipt by key. To replay a write, repeat the exact PUT or
complete the same upload ID with the same parts and checksums.

GET and HEAD return pending writes, including explicit enqueues. Read conditions
use the local ETag and acceptance time. Online LIST merges pending keys into
each authorized S3 page. After confirmation, conflict, or discard, the pending
object disappears from this view. The ETag in S3 can differ.

Set `offline=True` / `offline: true` to reopen an existing directory without
contacting S3. Omit profile, freshness, and TTL settings. You can enqueue in
either mode and use PUT and multipart uploads in write-back mode. Other
connections and workers can still transfer data.

Offline GET and HEAD select the pending write-back object first, then a pin,
then a complete cached object. Even a range request needs a complete local copy.
Missing data returns `OfflineMiss` (HTTP 503). Offline LIST shows only local
keys. An omitted key can still exist in S3.

Offline access trusts the local user. A pin can remain readable after access to
S3 is revoked. Reopen online to reconnect. mikrio revalidates retained responses
before allowing relaxed reuse again.

### Delivery workers

On an online connection, call `start_delivery` / `startDelivery` or run a
[foreground worker](operations.md#delivery-worker). Only one worker can run per
directory. Opening a store, writing an object, and calling `flush_deliveries` do
not start a worker.

```python
with store.start_delivery():
    summary = store.flush_deliveries(timeout_ms=30_000)
    print(summary.complete)
```

Flush waits for the deliveries open when the call started. Pass a positive
timeout in milliseconds. `complete` is true if all those deliveries were
confirmed or none were open. Closing a worker or its store stops the worker
without draining the queue.

Use `get_delivery` to check a receipt by ID or `list_deliveries` to page in
acceptance order. Pages default to 100 items and allow up to 1,000. Reuse the
directory and exact key and state filters for the next page. Close a
`get_delivery_body` result like any GET body. See
[delivery recovery](operations.md#recover-a-delivery) before using
`retry_delivery` or `discard_delivery`.

## Access administration

Native directory access is trusted administrative authority. On a local `Store`,
you can create, list, enable, disable, and delete principals, manage their
policies, and create, list, and revoke access keys. These methods do not manage
AWS identities.

New principals have no permissions. Apply an identity policy before using their
keys. A newly created secret is returned once; listing cannot recover it. Rotate
keys by creating and verifying a replacement before revoking the old key.
Revoking the last key is required before deleting a principal.

Generated listener credentials are temporary owner authority, scoped to the
listener. They are distinct from persistent application keys, which can be used
across listeners and restarts. Native access must not be given to an untrusted
process whose permissions are meant to be restricted by HTTP policies.

## C embedding

The header uses fixed-width fields, sized byte spans, and opaque handles. Follow
each function's pointer, length, alignment, and output initialization contract.
The implementation can validate lengths and discriminants but cannot prove that
an arbitrary caller pointer is live.

Use the matching release function for every owned result, error, body, server,
and store. Close waits for work to finish and reports failures; release frees
ownership and must not replace a successful close. Callback buffers cannot
outlive their call unless the header expressly transfers ownership. Keep native
code loaded while handles, callbacks, or work can still refer to it.

For explicit delivery, put a delivery ID and a pointer to a PUT input with a
declared length in `mikrio_v1_enqueue_object_input_t`. Pass it to
`mikrio_v1_s3_store_begin_enqueue_object`. Finish or abort the writer before
release. Only `mikrio_v1_enqueue_writer_finish` returns a receipt. Release
receipts, workers, pages, summaries, and bodies independently. Views borrow
their parent allocation.

The archive contains the versioned ABI library, its linker name or Windows
import library, the SQLite companion, and the header. Deploy those files
together.

## Versioning

All released first-party packages share one version. Rust, Python, and Node.js
APIs may evolve before 1.0; incompatible changes must be explained in release
notes. Internal Rust crates are implementation details even when published as
dependencies.

The C ABI uses major version 1 (`mikrio_v1_*`). Incompatible changes require a
new ABI major. Package versions, ABI versions, storage format versions, and
marker encodings are independent. See the
[migration guide](storage.md#format-and-migration) for upgrade and rollback
limits.
