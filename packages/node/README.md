# @mikrio/node

Embedded object storage for Node.js and TypeScript, with an optional
S3-compatible HTTP listener.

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

ESM and CommonJS share the same native implementation. TypeScript declarations
are included. Native packages are selected for the operating system and CPU;
there is no install script or compiler fallback. Keep the matching SQLite
companion with its native package.

For an existing AWS S3 bucket, use `S3Store` to cache reads, pin files for
offline use, and
[queue uploads](https://meltyshev.github.io/mikrio/guides/offline-upload/). Pass
`store.clientConfig()` to `S3Client` to use the AWS SDK in the same process.

## Experimental S3 tests

`@mikrio/node/testing` starts a disposable S3 endpoint in the current worker.
Both `import` and `require` work. Install the AWS SDK separately for this
example.

```typescript
import assert from "node:assert/strict";
import { PutObjectCommand, S3Client } from "@aws-sdk/client-s3";
import { withS3Test } from "@mikrio/node/testing";

await withS3Test({ buckets: ["photos"] }, async (s3) => {
  const client = new S3Client({ ...s3.clientConfig(), maxAttempts: 1 });

  try {
    await client.send(
      new PutObjectCommand({
        Bucket: "photos",
        Key: "cover.jpg",
        Body: "picture",
      }),
    );

    const page = await s3.events({ operation: "PutObject" });

    assert.deepEqual(
      page.items.map((event) => event.status),
      [200],
    );
  } finally {
    client.destroy();
  }
});
```

Pass `buckets` and `rules`, or one parsed `scenario` with `schemaVersion: 1`.
Use the original JSON field names in scenarios and in `await s3.arm(rule)`.
`events` also accepts `bucket`, `key`, `ruleId`, `after`, and `limit`. Pass
`page.next` as `after` to continue. `await s3.verify()` checks expectations
without closing. For manual ownership, use `await startS3Test(options)` and
`await s3.close()` in a `finally` block. Close returns the final rule counts on
success. Keep live handles in their original worker.

`clientConfig()` returns a copy of the endpoint, region, credentials, and
path-style options. Keep these settings and `connection` private. The
application owns SDK clients, retry settings, and response bodies.

`S3TestError` includes `code`, `closed`, and, when available, `rules`. On
`CleanupFailed`, retry `await error.cleanup.close()`. Inspect `openError` and
`verificationError` for the underlying failures. If the callback and teardown
both fail, `withS3Test` throws an `AggregateError` with the callback failure
first. See the
[retry example](https://meltyshev.github.io/mikrio/guides/testing-node/).

See the [project documentation](https://meltyshev.github.io/mikrio/) for the
API, compatibility, platform limits, and backup and recovery.

Licensed under Apache-2.0. Native dependencies have separate bundled notices.
