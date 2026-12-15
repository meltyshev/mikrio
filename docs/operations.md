---
description:
  Run the mikrio CLI, manage an S3 cache and queued uploads, issue local
  credentials, and back up or restore a store.
---

# Operations

Use a dedicated directory on a local filesystem, owned by the application
account. Protect backups with the same care as the live store: they contain
object data, security configuration, and persistent signing material. See
[support](../SUPPORT.md) for platform boundaries and [storage](storage.md) for
the managed-directory model.

## CLI

Download the CLI archive for your platform from
[GitHub Releases](https://github.com/meltyshev/mikrio/releases). Verify it
against `SHA256SUMS`, then extract it into a new directory. Keep the executable,
SQLite companion, runtime receipt, and notices together. Add that directory to
`PATH`. A standalone `cargo install` does not deploy the required companion and
is not the documented CLI installation route.

```sh
mikrio init ./storage --bucket uploads --json
mikrio serve ./storage --port 9000
```

`init` creates or reopens storage without a listener. `serve` creates or reopens
storage, optionally ensures buckets, and runs until shutdown. Repeating setup
preserves existing region, identity, policies, keys, and objects. Bucket setup
is a sequence of independent commits, so failed startup does not undo earlier
setup.

Run `mikrio --help` and each subcommand's `--help` for the complete arguments.
All administration commands require an existing recognized store. The
experimental [test commands](guides/testing-cli.md) create a disposable store
and take no store directory.

| Command                           | Purpose                                 |
| --------------------------------- | --------------------------------------- |
| `init`                            | Open a local store and set up buckets   |
| `serve`                           | Start a local S3 listener               |
| `s3 run/serve`                    | Connect to an existing AWS S3 bucket    |
| `cache stats/pin/unpin`           | Inspect usage or manage snapshots       |
| `cache evict/clear`               | Remove cached responses                 |
| `delivery run/flush`              | Deliver uploads or wait for completion  |
| `delivery list/get`               | Inspect delivery receipts               |
| `delivery retry/discard`          | Retry or abandon a delivery             |
| `test run`                        | Run a program with a private endpoint   |
| `test stdio`                      | Control a fixture over private pipes    |
| `principal create/get/list`       | Create or inspect identities            |
| `principal enable/disable/delete` | Control identity lifetime               |
| `access-key create/list/revoke`   | Manage application credentials          |
| `policy apply/get/delete`         | Read or change identity/bucket policies |

## S3 connections

Use `mikrio s3 run` to run a program against an existing AWS S3 bucket or
`mikrio s3 serve` to keep a private loopback listener open. Use a separate
[S3 directory](storage.md#s3-directories). The first example runs the
[boto3 listing script](guides/s3-cache.md#list-local-objects-with-the-cli)
online. Use your own bucket, region, and 12-digit bucket owner account ID.

```sh
mikrio s3 run ./photos-data --bucket field-photos --region eu-west-1 \
  --expected-bucket-owner 123456789012 -- python list_objects.py field-photos

mikrio s3 serve ./photos-data --bucket field-photos --region eu-west-1 \
  --expected-bucket-owner 123456789012 --port 9000 --json
```

`s3 run` starts the program after `--`, preserves its standard streams, and
passes through a failing exit status. It replaces inherited `AWS_*` settings
with the listener endpoint, temporary credentials, region, and a single attempt.
It disables shared profiles and instance metadata lookup in the child and sets
`NO_PROXY` and `no_proxy` for loopback. Omit `--json`.

Use a program that only needs S3 and honors `AWS_ENDPOINT_URL_S3`, such as a
Python script using `boto3.client("s3")`. Explicit endpoint, credential, or
region settings can bypass the listener. The launcher does not isolate the
network. For applications that also use other AWS services, configure an
[embedded client](api.md#embedded-s3) instead.

`s3 serve` defaults to an OS-assigned port. Protect the readiness output. It
includes the endpoint, region, and temporary credentials, which expire when the
listener stops. Use Signature Version 4, path-style addressing, and a single
attempt. JSON readiness also reports `writeMode`, `offline`, and `worker`.

### Connection options

- `--profile` selects the AWS profile mikrio uses to contact S3.
- `--capacity-bytes` and `--min-free-bytes` take decimal bytes or whole units
  such as `512MiB` or `2GiB`. Supported suffixes are `KiB`, `MiB`, `GiB`, and
  `TiB`.
- `--freshness` defaults to `strict`. Use `--freshness ttl --ttl-seconds 300` if
  five minutes of stale data or permissions are acceptable. Reserve
  `--freshness immutable` for keys that never change. See
  [cache freshness](api.md#freshness-and-retention).
- `--write-mode` defaults to `write-through`. Use a new directory for
  `write-back` and supply the same mode on every launch. Successful writes are
  durable locally. Check delivery before relying on S3 visibility.
- `--offline` requires an existing directory. Omit profile, freshness, and TTL
  options. The listener serves only [local data](compatibility.md#s3-store).

In online write-back mode both CLI commands start a
[delivery worker](#delivery-worker) by default. Pass `--no-worker` in that mode
if a separate process handles delivery. Shutdown stops the worker without
draining the queue. An offline process never starts a worker. Other processes
can still transfer data.

```sh
mikrio s3 serve ./photo-outbox --bucket field-photos --region eu-west-1 \
  --expected-bucket-owner 123456789012 --write-mode write-back --offline --json
```

### Cache administration

Use `cache` commands on an existing S3 directory. The CLI reads the bucket
settings from the directory. Only `pin` contacts S3 and accepts `--profile`.

```sh
mikrio cache pin ./photos-data --key originals/4217.jpg
mikrio cache stats ./photos-data --json
mikrio cache unpin ./photos-data --key originals/4217.jpg
mikrio cache evict ./photos-data --key originals/4217.jpg
mikrio cache clear ./photos-data
```

`pin` protects a [complete snapshot](guides/s3-cache.md). `unpin` releases that
protection. `evict` removes replaceable entries for one key and `clear` removes
them for all keys. Both preserve pins and queued uploads and report
`entriesRemoved`, `bytesRetired`, and `entriesSkipped`.

Use `stats` to inspect [space usage](storage.md#s3-directories). Parse byte
totals as exact integers. Each CLI invocation opens a new connection, so `stats`
cannot show traffic from another process. Read traffic counters in the
application making the requests.

### Delivery worker

Run one worker per directory. The worker can run after the
[producer exits](guides/offline-upload.md). Give its AWS identity permission for
conditional writes, verification reads, multipart uploads, part listing, and
aborts. Configure cleanup of incomplete uploads on the bucket. Protect the
destination prefix from replacement, deletion, and expiration.

```sh
mikrio delivery run ./photo-outbox --profile uploads --json
```

The `ready` event means the worker owns the directory. It does not check AWS
access. A second worker gets `StoreBusy`. For unattended delivery, configure a
supervisor to restart the worker on failure and at host startup.

Monitor free space, `deliveryBytes`, `acceptedAt`, `attempts`, `nextAttemptAt`,
and `lastErrorCode`. Allow space for uploads during an outage. When space runs
out, keep new files at the source. An outage never expires an accepted file.

### Recover a delivery

Inspect receipts in an existing S3 directory. Use `--key` or `--state` to filter
the list. Pass `nextContinuationToken` as `--continuation-token` with the same
filters to read the next page. Use the `deliveryId` from the receipt in place of
`north-4216`.

```sh
mikrio delivery list ./photo-outbox --state uncertain --max-results 100 --json
mikrio delivery get ./photo-outbox --delivery-id north-4216 --json
```

| State            | What to do                                           |
| ---------------- | ---------------------------------------------------- |
| `Pending`        | Check that a worker is running.                      |
| `Uploading`      | Wait for the active attempt to finish.               |
| `RetryScheduled` | Check `nextAttemptAt` for the automatic retry.       |
| `Blocked`        | Resolve the issue reported in `lastErrorCode`.       |
| `Uncertain`      | Preserve the file and restore read access to S3.     |
| `Conflict`       | Keep the S3 object and recover the local file by ID. |
| `Confirmed`      | Check reader access before sharing a link.           |
| `Discarded`      | The receipt remains. The local file was released.    |

For `Configuration`, check the worker's credentials and profile. For an
uncertain upload, investigate missing proof or a digest mismatch before
retrying. A retry schedules another attempt or verification. It cannot force an
overwrite.

```sh
mikrio delivery retry ./photo-outbox --delivery-id north-4216 --json
mikrio delivery flush ./photo-outbox --timeout-ms 30000 --json
```

`flush` waits for work open at the start without starting a worker. An
incomplete flush exits 1 with a summary. Check `timedOut` and the state counts.
An empty flush can succeed after a discard. Verify the individual receipt when a
particular file matters.

Check `cleanupPending` for known incomplete uploads and `orphanRisk` for a
possible lost initiation reply. Review the bucket's uploads before intervening.
A key alone cannot identify the owner of an upload.

When `localAvailable` is true, use `get_delivery_body` with the exact ID to
export a private copy. Verify its length and SHA-256 against the receipt and
sync the file. A released body returns `BodyUnavailable`. A missing or damaged
file can cause `StoreCorrupt`. Stop work and preserve the directory for
[investigation](#failure-handling).

**Discard can destroy the last copy.** After verifying a replacement, use
`mikrio delivery discard ./photo-outbox --delivery-id ID --sha256 HASH` with the
full lowercase receipt digest. Active, uncertain, confirmed, or unsettled
multipart work cannot be discarded. Discard never deletes an object from S3.

### Application approval

A worker can deliver an object as soon as the application
[enqueues it](api.md#explicit-delivery). Keep unapproved files outside the
store. Commit approval and the immutable source identity together in the
application database.

The [Python example](../examples/python/deliver_approved.py) scans committed
approvals in this application-owned SQLite table.

```sql
CREATE TABLE attachments (
    delivery_id TEXT PRIMARY KEY,
    store_id TEXT NOT NULL,
    object_key TEXT NOT NULL,
    source TEXT NOT NULL,
    byte_length INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    approved INTEGER NOT NULL DEFAULT 0,
    accepted INTEGER NOT NULL DEFAULT 0,
    ready INTEGER NOT NULL DEFAULT 0,
    UNIQUE (store_id, object_key)
);
```

Record `store.info.store_id`, the source path, the file length, and its
lowercase SHA-256. After committing approval, call
`scan(database, store, can_read)` on a separate database connection. Keep the
source until the application records acceptance.

Run the scan again after delivery and on restart. It reuses the same ID after a
lost reply and marks a file ready only after confirmation and an access check
with the intended reader's identity.

## Application credentials

Use these commands with a local `Store`. For an existing AWS bucket, configure
[S3 credentials](#s3-connections) on the host.

1. Create a principal with
   `mikrio principal create ./storage --name app --json`.
2. Apply its policy with
   `mikrio policy apply ./storage --principal-id ID --file app-policy.json`. A
   new principal has no grants. The policy replaces the whole document; a
   rejected replacement preserves the previous policy.
3. Issue a key with
   `mikrio access-key create ./storage --principal-id ID --json`. Store the
   returned ID and one-time secret securely.
4. Test allowed and denied requests. Rotate by creating and testing a
   replacement key before revoking the old one. Listing keys cannot recover
   their secrets.

Policy commands take exactly one principal or bucket target. `--file -` reads
stdin explicitly. Principal and key listings return one bounded page at a time.
Deleting a principal requires revoking its remaining keys first.

Native administration can run while another local process serves requests. It
also permits policy recovery after HTTP lockout, without editing SQLite or
creating a separate administrative endpoint.

Generated listener credentials identify a temporary owner and expire with their
listener. Do not distribute them as application credentials. Only the local
`serve` command uses host, public origin, and bootstrap credential settings.
Flags take precedence over corresponding lowercase `mikrio_` environment
variables. Credential secrets have no command-line flags and supplied secrets
are not echoed.

## Output and exit status

`--json` emits schema 1 records. Generated readiness and key-creation output can
contain secrets. Always check the final exit status. Output or close can fail
after a mutation committed. Exit 0 is success, 2 is an argument or configuration
error, and 1 is an operation, runtime, or I/O failure. Both `s3 run` and
`test run` preserve a failing child's exit status.

Machine output is newline-delimited JSON. stdout carries `result` or `ready`
events; stderr carries `error` or `diagnostic` events. Every record has
`schemaVersion: 1`. Result fields use camelCase, absent optional fields are
omitted, and timestamps use UTC RFC 3339 with three fractional digits and `Z`.
Consumers must tolerate added fields and check the schema version.

Errors use the same codes as the language APIs, including `OperationCanceled`.
Their `phase` identifies `arguments`, `input`, `open`, `operation`, `output`, or
`close`; `command` is omitted when parsing cannot identify it. Match `code` and
`mutationOutcome`, never message text. Command and flag names, environment
names, exit meanings, and JSON schema 1 are compatibility commitments;
incompatible machine output requires a new schema version.

## Shutdown and diagnostics

SIGINT/SIGTERM, or Ctrl+C on Windows, request orderly shutdown. The process
waits for the listener and store to finish closing. There is no implicit
shutdown timeout. Host applications should stop issuing work and URLs, wait for
their tasks and clients to finish, then close bodies, listeners, and stores.

Stopping the listener does not stop direct native users. Closing one connection
leaves independently opened stores usable. An expired application timeout does
not prove native work stopped or make an uncertain mutation safe to repeat.

Host diagnostics are bounded and redacted; repeated maintenance failures and
dropped observations are reported without blocking storage work. Configure the
host's logger to collect diagnostics. Use typed codes and mutation outcomes for
programmatic error handling.

## HTTPS and browser access

The local `Store` listener serves HTTP. Terminate TLS at a reverse proxy and
configure the application's SDK with the externally reachable origin and
path-style addressing. Set `public_endpoint` / `publicEndpoint` when generated
response URLs need that origin. Keep the internal listener on loopback or a
protected private interface.

Preserve the signed Host, path, query, and headers. Do not normalize object-key
paths, rewrite the signing origin, inject permissive CORS, or infer
authorization from forwarding headers. Configure bucket CORS for the real
application origin. For streamed uploads and long copies, set deliberate
body-size, buffering, and timeout policies. Certificate and hostname
verification must remain enabled.

The [attachment example](../examples/node/attachments/README.md) shows the
application workflow. The [browser tests](../SUPPORT.md#s3-testing-preview) run
on loopback. Test the public origin, proxy, and CORS rules in your deployment.

## Backup and recovery

A live directory copy or SQLite-only backup is not a supported backup. Freeze
all access for the affected store and coordinate the application's own database.

1. Stop writes, URL issuance, cleanup jobs, delivery workers, listeners, and
   every native user. Prevent automatic restarts and new openers throughout the
   copy. Wait for successful shutdown or confirmed process termination.
2. Copy the complete directory into a new empty destination outside the source.
   Include hidden files, the marker, database and existing sidecars, payloads,
   staging, and guard files. Do not tidy or checkpoint the files manually. Do
   not use hard links to mutable source files.
3. Verify a path, size, and content-digest manifest against the frozen source.
   Retain the version, storage format, backup time, and application recovery
   point outside the store. Keep the verified backup unchanged.
4. Restore into another new directory. Never overlay a live store or mix
   database files and payloads from different backups. Verify the manifest
   before opening.
5. Keep the restored application isolated. Normal open can immediately recover
   state and resume expiration. Check expected objects, metadata, configuration,
   and required multipart state through the public API.
6. For an S3 directory, check delivery receipts against S3 and the application
   database before starting a worker. For a local store, review restored
   principals, policies, public-access settings, and keys. A backup can restore
   previously revoked credentials; revoke or rotate them before starting the
   restored listener. Reconcile application references before enabling automatic
   orphan deletion or ordinary traffic.

Preserve a complete uncleanly stopped store before opening a recovery copy. WAL
files can contain acknowledged writes. Opening is not a read-only forensic mode,
and there is no option to suspend lifecycle expiration. Keep backups on storage
appropriate to the application's device-loss and retention requirements.

## Failure handling

For space, inode, quota, permission, or I/O failures, stop unnecessary producers
and correct the external resource problem. Reclamation itself can require space
for metadata and journals. Never remove engine-owned payloads to free capacity.

For suspected corruption, stop writers, preserve the complete store offline, and
investigate a separate copy. Do not reset the store, remove sidecars, vacuum, or
edit internal rows. Record redacted version, platform, error, and operation
context for [support](../SUPPORT.md).

Before an upgrade, preserve a verified backup and follow the release's format
compatibility instructions. An old binary cannot downgrade a newer store. A
rollback through a pre-upgrade backup also requires reconciling later writes.
