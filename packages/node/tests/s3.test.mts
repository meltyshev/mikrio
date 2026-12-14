import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { inspect } from "node:util";
import { S3Store, StorageError, type S3OpenOptions } from "@mikrio/node";

await test("S3 open and scope checks are local and need no SDK", async () => {
  const root = await mkdtemp(join(tmpdir(), "mikrio-s3-"));

  const options: S3OpenOptions = {
    directory: join(root, "cache"),
    bucket: "field-photos",
    expectedBucketOwner: "012345678901",
    region: "eu-west-1",
    profile: "no-credentials-on-open",
    minFreeBytes: 0n,
  };

  try {
    await assert.rejects(S3Store.open({ ...options, capacityBytes: 0n }), {
      code: "InvalidArgument",
    });

    await assert.rejects(
      S3Store.open({ ...options, capacityBytes: 1n << 64n }),
      { code: "InvalidArgument" },
    );

    await assert.rejects(
      S3Store.open({ ...options, createIfMissing: false }),
      StorageError,
    );

    for (const policy of [
      { offline: true },
      { freshness: "Ttl" },
      { freshness: "Ttl", ttlSeconds: 0 },
      { freshness: "Ttl", ttlSeconds: 1.5 },
      { freshness: "Immutable", ttlSeconds: 30 },
    ] as const) {
      await assert.rejects(S3Store.open({ ...options, ...policy }), {
        code: "InvalidArgument",
      });
    }

    const store = await S3Store.open(options);

    try {
      assert.equal(store.info.capacityBytes, 1n << 30n);
      assert.equal(store.info.minFreeBytes, 0n);
      assert.equal(store.info.freshness, "Strict");
      assert.equal(store.info.writeMode, "WriteThrough");
      assert.equal(store.info.offline, false);
      assert.equal(store.info.ttlSeconds, undefined);
      assert.equal((await store.clearCache()).entriesRemoved, 0n);
      assert.equal((await store.getCacheStats()).pinnedBytes, 0n);
      const first = store.clientConfig();
      const second = store.clientConfig();
      assert.notEqual(first.endpoint, second.endpoint);
      assert.match(first.endpoint, /^https:\/\/[a-z0-9-]+\.invalid$/);

      for (const settings of [first, first.credentials]) {
        assert.equal(inspect(settings), "[REDACTED]");
        assert.equal(JSON.stringify(settings), '"[REDACTED]"');
      }

      first.requestHandler.destroy();
      second.requestHandler.destroy();

      await assert.rejects(store.headBucket({ bucket: "unrelated-bucket" }), {
        code: "AccessDenied",
        remoteStatus: undefined,
        mutationOutcome: undefined,
      });

      await assert.rejects(
        store.getObject({
          bucket: options.bucket,
          key: "preview",
          partNumber: 1,
        }),
        {
          code: "UnsupportedOperation",
        },
      );

      const foreign = { bucket: "another-bucket", key: "key" };

      for (const operation of [
        () => store.putObject({ ...foreign, body: Buffer.from("data") }),
        () => store.deleteObject(foreign),
        () => store.createMultipartUpload(foreign),
        () => store.pinObject(foreign),
        () => store.unpinObject(foreign),
        () => store.evictObject(foreign),
      ]) {
        await assert.rejects(operation(), {
          code: "AccessDenied",
          mutationOutcome: "NotCommitted",
        });
      }

      await assert.rejects(store.listen({ host: "0.0.0.0" }), {
        code: "InvalidArgument",
      });

      assert.equal((await store.getCacheStats()).remoteRequests, 0n);
    } finally {
      await store[Symbol.asyncDispose]();
    }

    assert.equal(store.info.bucket, options.bucket);
    await assert.rejects(store.getCacheStats(), { code: "StoreClosed" });
    await store.close();
  } finally {
    await rm(root, { force: true, recursive: true });
  }
});

await test("local handoff returns a durable receipt and a separate body", async () => {
  const root = await mkdtemp(join(tmpdir(), "mikrio-delivery-"));

  const store = await S3Store.open({
    directory: join(root, "cache"),
    bucket: "field-photos",
    expectedBucketOwner: "012345678901",
    region: "eu-west-1",
    minFreeBytes: 0n,
  });

  try {
    const worker = await store.startDelivery();
    await assert.rejects(store.startDelivery(), { code: "StoreBusy" });
    await worker.close();
    await worker.close();

    const id = { deliveryId: "photo-42" };

    const input = {
      ...id,
      bucket: store.info.bucket,
      key: "originals/42",
      contentLength: 4n,
      body: Buffer.from("data"),
    };

    const receipt = await store.enqueueObject(input);

    assert.equal(receipt.state, "Pending");
    assert.ok(receipt.acceptedAt instanceof Date);
    assert.deepEqual(await store.enqueueObject(input), receipt);
    assert.equal((await store.getCacheStats()).deliveryBytes, 4n);
    assert.equal((await store.getDelivery(id)).sha256, receipt.sha256);
    assert.equal((await store.retryDelivery(id)).attempts, 0);

    const page = await store.listDeliveries({
      state: "Pending",
      maxResults: 1,
    });

    assert.deepEqual(page.items, [receipt]);
    assert.equal(page.nextContinuationToken, undefined);

    const summary = await store.flushDeliveries({ timeoutMs: 1 });
    assert.equal(summary.pending, 1n);
    assert.equal(summary.timedOut, true);

    const body = await store.getDeliveryBody(id);
    assert.deepEqual(await body.readAll({ maxBytes: 4 }), input.body);
    await body.close();

    const result = await store.discardDelivery({
      ...id,
      sha256: receipt.sha256,
    });

    assert.equal(result.state, "Discarded");
    assert.equal(result.localAvailable, false);

    await assert.rejects(store.getDeliveryBody(id), {
      code: "BodyUnavailable",
    });

    assert.equal((await store.getCacheStats()).remoteRequests, 0n);
  } finally {
    await store.close();
    await rm(root, { force: true, recursive: true });
  }
});
