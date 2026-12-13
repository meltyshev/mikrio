---
description: Test how an S3 client handles failed uploads and lost replies.
---

# Test S3 failures locally

Test how an S3 client handles failed uploads and lost replies. Give each test a
disposable store with its own loopback endpoint and credentials. A scenario
creates buckets and sets rules for matching requests. Closing the fixture checks
the rules and removes the store.

Start with [Python](testing-python.md), [Node.js](testing-node.md),
[Rust](testing-rust.md), or the [CLI](testing-cli.md). The testing APIs and
private CLI protocol are [experimental](../../SUPPORT.md#s3-testing-preview).

## Configure the client

Use the fixture's complete `http://127.0.0.1:PORT` endpoint, `us-east-1` region,
and both credential fields. Sign requests with Signature Version 4. Use
path-style addressing so the bucket stays in the URL path. Fail the test if any
setting is missing. Disable proxies, redirects to other hosts, metadata lookup,
and shared AWS profiles. Restrict networking to loopback.

For manual retries, allow one HTTP attempt per call. To test automatic retries,
use a separate client in standard mode with two total attempts. Each attempt can
trigger a rule. Use a replayable body and keep the SDK's default checksum
settings.

The Go SDK can reject a nonseekable HTTP upload before sending the PUT. In .NET,
check both `MaxErrorRetry` and `MaxStaleConnectionRetries` when testing a lost
reply.

## Retry an upload

Save [`retry.json`](../../examples/scenarios/retry.json) to reject the first PUT
to `photos/cover.jpg`.

```json
--8<-- "examples/scenarios/retry.json"
```

Run the [CLI example](testing-cli.md) or load the same file in an embedded test.
Pass the parsed object as `scenario` to `s3_test` in Python or in the options to
`withS3Test` in Node.js. In Rust, pass the file bytes to `Scenario::from_json`
and use the builder's `scenario` method.

Expect `SlowDown` and check that HEAD returns 404. Retry once and compare the
downloaded bytes with the original. With automatic retries, one successful SDK
call should produce the same two PUT entries, 503 and 200.

## Reconcile a lost write

Use [`lost-write.json`](../../examples/scenarios/lost-write.json) to store
`reports/42` without returning the successful PUT response.

```json
--8<-- "examples/scenarios/lost-write.json"
```

Send `If-None-Match: *` and metadata `write-id=A`. The first call fails with a
transport error. Repeating the conditional PUT returns 412. Read the object
through another client. Treat the write as successful only if both the ID and
bytes match.

Repeat in a fresh store without the rule. Have writer B create the object first.
The same 412 now indicates a conflict. An ETag alone cannot identify the writer.

## Recover a multipart upload

Use [`multipart.json`](../../examples/scenarios/multipart.json) to upload
`photos/video.mp4` in three parts of 5 MiB, 5 MiB, and 1 byte.

```json
--8<-- "examples/scenarios/multipart.json"
```

Start the first two parts together. Only part 1 should be delayed. Upload part 3
three times, expecting two 503s followed by success. Complete the upload in part
order with the returned ETags and checksums.

After the lost reply, compare the downloaded bytes with the original and check
that the upload is gone. Repeating completion locally returns `NoSuchUpload`.
Abort unfinished uploads when handling a failure.

## Scenario reference

The [JSON schema](../../examples/scenarios/scenario.schema.json) describes the
fields. Set `schemaVersion` to 1. Both `buckets` and `rules` default to empty
arrays. Use up to 64 distinct bucket names and 128 rules. mikrio also checks
bucket names, key lengths in bytes, and unique rule IDs. Scenario files must be
UTF-8, at most 256 KiB, and at most 16 levels deep. Unknown fields, duplicate
properties, and trailing data are errors.

Each rule has an `id`, a `match`, and an `action`. Start the ID with an ASCII
letter and use up to 47 more ASCII letters, digits, underscores, or hyphens. IDs
appear in diagnostics. The optional `times` field defaults to 1 and accepts
values from 1 through 1000. To add a rule after setup, call `arm` before sending
the request. The same 128-rule limit applies.

Match an `operation` and a `bucket`. Optionally add an exact `key` or a `prefix`
of 1 to 1024 UTF-8 bytes. Matching uses the decoded text, including case,
repeated slashes, plus signs, and percent characters. Only `UploadPart` accepts
`partNumber`, from 1 through 10000.

mikrio applies the first matching rule that has not reached its limit. A
rejected signature or browser preflight cannot consume a PUT rule.

| `action.type`  | Effect                                                   |
| -------------- | -------------------------------------------------------- |
| `fail`         | Set `code` to `SlowDown` (503) or `InternalError` (500). |
| `delay`        | Wait `ms` milliseconds (1 to 5000) before dispatch.      |
| `loseResponse` | Close the connection after a successful write.           |

The fixture rejects or delays a request before it reaches storage. All three
actions work on `PutObject`, `CreateMultipartUpload`, `UploadPart`, and
`CompleteMultipartUpload`. Only `fail` and `delay` apply to `GetObject`,
`HeadObject`, `DeleteObject`, and `AbortMultipartUpload`. HEAD errors have no
response body. Rules cannot target copies, signed form POSTs, or bucket
operations.

## Read the journal

Read `events` after consuming response bodies. `attempt` records the order the
fixture accepted requests. `seq` records the order they finished. Check `status`
and `errorCode` (`error_code` in Python and Rust) alongside `outcome`,
`delivery`, and `effect`. A write can have a `Committed` outcome and a
`suppressed` reply. Confirm the result through S3.

Filter by `operation`, `bucket`, or `ruleId` (`rule_id` in Python and Rust). A
`key` filter also requires a bucket. Pass `next` as the next page's `after`
cursor, even when filtering. Pages default to 64 entries and allow up to 128.
The journal keeps the last 1024 completed requests. If `TraceGap` reports that
you missed entries, restart the test and read pages more often.

Call `verify` once requests finish to check the rules without closing. Each
rule's `applied` count must equal `times`. If a request claims a rule but the
action never takes effect, verification fails even after a retry. Keep
credentials, signed URLs, request bodies, upload IDs, and private paths out of
reports.

## Migrate a test

| Existing setup | Change                                                   |
| -------------- | -------------------------------------------------------- |
| Moto           | Inject a signed HTTP client and consume response bodies. |
| LocalStack     | Separate the S3 test from IAM, STS, and other services.  |
| MinIO          | Replace the shared bucket with a fresh store per test.   |
| S3Mock         | Start the CLI for each test and check its exit status.   |

Check [S3 compatibility](../compatibility.md) before migrating. Keep tests for
provider-specific behavior separate. Fixtures use HTTP, path-style URLs, and the
real clock for presigned requests. They accept signed chunks up to 128 KiB for
the Java SDK. The ordinary listener's limit is 64 KiB.

## Troubleshooting

| Symptom            | Check                                                   |
| ------------------ | ------------------------------------------------------- |
| No events          | Check client validation, the endpoint, and open bodies. |
| Unexpected retries | Count attempts by the SDK and transfer helper.          |
| Signature rejected | Check region, clock, URL, and signed headers.           |
| Bucket in hostname | Enable path-style addressing.                           |
| Missing companion  | Keep SQLite beside the matching native library.         |
| Browser blocks PUT | Check the page origin, port, and CORS preflight.        |
| `Busy`             | Finish streams, await workers, and close clients.       |
| `CleanupFailed`    | Retry close on the same live handle.                    |

Fail the test if cleanup remains unconfirmed. For browser requests, check the
[allowed method and headers](browser-upload.md) before retrying the upload.
