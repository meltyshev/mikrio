// The SDK sends signed requests in process to a store backed by a local listener.
import assert from "node:assert/strict";
import { channel } from "node:diagnostics_channel";
import { mkdtemp, rm } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable } from "node:stream";
import { brotliCompressSync, gzipSync } from "node:zlib";
import {
  GetObjectCommand,
  PutObjectCommand,
  DeleteObjectCommand,
  HeadBucketCommand,
  ListObjectsV2Command,
  S3Client,
} from "@aws-sdk/client-s3";
import { Upload } from "@aws-sdk/lib-storage";

const require = createRequire(import.meta.url);
const dist = process.argv[2];
const { Store, S3Store } = require(join(dist, "index.cjs"));
const { fromNative } = require(join(dist, "s3.cjs"));
const addon = require(join(dist, "native.cjs")).loadNative();
const root = await mkdtemp(join(tmpdir(), "mikrio-s3-"));
const directory = join(root, "origin");
const bucket = "field-photos";
const key = "originals/4217.jpg";
const data = Buffer.alloc(9 << 20, 42);

try {
  const origin = await Store.open({ directory });

  const control = await addon.open(
    directory,
    undefined,
    false,
    new addon.NativeCancellation(),
  );

  const server = await control.listen({}, new addon.NativeCancellation());

  try {
    await origin.createBucket({ bucket });
    await origin.putObject({ bucket, key, body: data });

    const options = {
      directory: join(root, "cache"),
      region: origin.info.region,
      bucket,
      expectedBucketOwner: (await origin.getOwnerInfo()).accountId,
      minFreeBytes: 0n,
    };

    const sockets = channel("net.client.socket");
    let connections = 0;

    function connected() {
      connections++;
    }

    sockets.subscribe(connected);

    for (const warm of [false, true]) {
      const connection = await addon.openS3Fixture(
        options,
        new addon.NativeCancellation(),
        server,
      );

      const store = fromNative(connection);
      const client = new S3Client(store.clientConfig());
      const other = new S3Client(store.clientConfig());

      try {
        const foreign = new S3Client({
          ...store.clientConfig(),
          credentials: other.config.credentials,
        });

        try {
          await assert.rejects(
            foreign.send(new HeadBucketCommand({ Bucket: bucket })),
            (error) => error.$metadata.httpStatusCode === 403,
          );

          assert.equal((await store.getCacheStats()).remoteRequests, 0n);
        } finally {
          foreign.destroy();
          other.destroy();
        }

        const response = await client.send(
          new GetObjectCommand({
            Bucket: bucket,
            Key: key,
            Range: "bytes=0-65535",
          }),
        );

        assert.equal(response.$metadata.httpStatusCode, 206);
        assert.equal(response.ContentRange, "bytes 0-65535/9437184");

        assert.deepEqual(
          Buffer.from(await response.Body.transformToByteArray()),
          data.subarray(0, 65536),
        );

        const stats = await store.getCacheStats();
        assert.equal(stats.remoteReadBytes, warm ? 0n : 65536n);
        assert.equal(stats.localReadBytes, warm ? 65536n : 0n);
        assert.equal(stats.validationRequests, warm ? 1n : 0n);

        await client.send(new HeadBucketCommand({ Bucket: bucket }));

        const page = await client.send(
          new ListObjectsV2Command({ Bucket: bucket }),
        );

        assert.equal(page.Contents[0].Key, key);
        const head = await store.headObject({ bucket, key });
        assert.equal(head.contentLength, BigInt(data.length));

        const native = await store.getObject({
          bucket,
          key,
          range: "bytes=0-65535",
        });

        assert.deepEqual(
          Buffer.from(await native.body.readAll({ maxBytes: 65536 })),
          data.subarray(0, 65536),
        );

        await native.body.close();

        const result = await client.send(
          new GetObjectCommand({ Bucket: bucket, Key: key }),
        );

        assert.deepEqual(
          Buffer.from(await result.Body.transformToByteArray()),
          data,
        );

        const write = { Bucket: bucket, Key: "writes/+%2f" };
        const payload = data.subarray(0, 130000);

        for (const input of [
          { Body: payload },
          { Body: Readable.from([payload]), ContentLength: payload.length },
        ]) {
          await client.send(new PutObjectCommand({ ...write, ...input }));
          const uploaded = await client.send(new GetObjectCommand(write));

          assert.deepEqual(
            Buffer.from(await uploaded.Body.transformToByteArray()),
            payload,
          );

          await client.send(new DeleteObjectCommand(write));
        }

        const target = { bucket, key: "writes/native" };
        await store.putObject({ ...target, body: Buffer.from("pinned") });
        await store.pinObject(target);
        assert.equal((await store.getCacheStats()).pinnedBytes, 6n);
        const upload = await store.createMultipartUpload(target);
        const partInput = { ...target, uploadId: upload.uploadId };

        const part = await store.uploadPart({
          ...partInput,
          partNumber: 1,
          body: Buffer.from("part"),
        });

        const parts = await store.listParts(partInput);
        assert.equal(parts.parts[0].etag, part.etag);

        await store.completeMultipartUpload({
          ...partInput,
          parts: [
            {
              partNumber: 1,
              etag: part.etag,
              checksumCrc64Nvme: part.checksumCrc64Nvme,
            },
          ],
        });

        assert.equal((await store.evictObject(target)).entriesSkipped, 1n);
        await store.unpinObject(target);
        await store.deleteObject(target);

        const controller = new AbortController();

        const aborted = await client.send(
          new GetObjectCommand({ Bucket: bucket, Key: key }),
          { abortSignal: controller.signal },
        );

        const reading = aborted.Body.transformToByteArray();
        controller.abort();
        await assert.rejects(reading, { name: "AbortError" });

        await assert.rejects(store.getObject({ bucket, key: "missing" }), {
          remoteCode: "NoSuchKey",
          remoteStatus: 404,
        });

        await assert.rejects(
          client.send(new GetObjectCommand({ Bucket: bucket, Key: "missing" })),
          { name: "NoSuchKey" },
        );
      } finally {
        client.destroy();
        await store.close();
      }
    }

    const outbox = {
      ...options,
      directory: join(root, "outbox"),
      writeMode: "WriteBack",
    };

    const pending = { Bucket: bucket, Key: "outbox/large" };
    const encoded = brotliCompressSync(gzipSync(Buffer.from("data")));

    for (const offline of [false, true]) {
      await using store = await S3Store.open({ ...outbox, offline });

      assert.equal(store.info.writeMode, "WriteBack");
      assert.equal(store.info.offline, offline);

      const put = await store.putObject({
        bucket,
        key: "small",
        body: Buffer.from("data"),
      });

      assert.ok(put.deliveryId);
      assert.equal(put.deliveryState, "Pending");
      const client = new S3Client(store.clientConfig());

      try {
        // The SDK adds aws-chunked only to the streaming replay.
        await client.send(
          new PutObjectCommand({
            Bucket: bucket,
            Key: "outbox/encoded",
            Body: offline ? Readable.from([encoded]) : encoded,
            ContentLength: encoded.length,
            ContentEncoding: "gzip, br",
          }),
        );

        const head = await store.headObject({ bucket, key: "outbox/encoded" });
        assert.equal(head.contentEncoding, "gzip, br");

        if (!offline) {
          await new Upload({
            client,
            params: { ...pending, Body: data },
          }).done();
        }

        const result = await client.send(new GetObjectCommand(pending));

        assert.deepEqual(
          Buffer.from(await result.Body.transformToByteArray()),
          data,
        );

        assert.equal((await store.getCacheStats()).remoteRequests, 0n);
      } finally {
        client.destroy();
      }
    }

    const remote = { bucket, key: pending.Key };
    await assert.rejects(origin.headObject(remote), { code: "NoSuchKey" });

    {
      const connection = await addon.openS3Fixture(
        outbox,
        new addon.NativeCancellation(),
        server,
      );

      await using store = fromNative(connection);
      await using worker = await store.startDelivery();
      assert.ok((await store.flushDeliveries({ timeoutMs: 30_000 })).complete);
      const result = await origin.getObject(remote);

      try {
        assert.deepEqual(
          Buffer.from(await result.body.readAll({ maxBytes: data.length })),
          data,
        );
      } finally {
        await result.body.close();
      }
    }

    sockets.unsubscribe(connected);
    assert.equal(connections, 0);

    const connection = await addon.openS3Fixture(
      options,
      new addon.NativeCancellation(),
      server,
    );

    {
      await using store = fromNative(connection);
      await using listener = await store.listen();
      const { accessKeyId, secretAccessKey } = listener.credentials;

      const client = new S3Client({
        endpoint: listener.endpoint,
        credentials: { accessKeyId, secretAccessKey },
        region: listener.region,
        forcePathStyle: true,
        maxAttempts: 1,
      });

      try {
        const input = { Bucket: bucket, Key: "listener/empty" };

        await client.send(
          new PutObjectCommand({ ...input, Body: Buffer.alloc(0) }),
        );

        const head = await origin.headObject({ bucket, key: input.Key });
        assert.equal(head.contentLength, 0n);
        await client.send(new DeleteObjectCommand(input));

        const photo = { Bucket: bucket, Key: "accepted/42" };

        const receipt = await store.enqueueObject({
          bucket,
          key: photo.Key,
          deliveryId: "photo-42",
          body: Readable.from([data]),
          contentLength: BigInt(data.length),
        });

        assert.equal(receipt.state, "Pending");

        await assert.rejects(client.send(new GetObjectCommand(photo)), {
          name: "NoSuchKey",
        });

        await assert.rejects(
          client.send(
            new PutObjectCommand({ ...photo, Body: Buffer.from("other") }),
          ),
          (error) =>
            error.name === "OperationAborted" &&
            error.$metadata.httpStatusCode === 409,
        );

        await using worker = await store.startDelivery();
        const summary = await store.flushDeliveries({ timeoutMs: 30_000 });
        assert.ok(summary.complete);

        const uploaded = await client.send(new GetObjectCommand(photo));

        assert.deepEqual(
          Buffer.from(await uploaded.Body.transformToByteArray()),
          data,
        );
      } finally {
        client.destroy();
      }
    }

    const reopened = await S3Store.open({ ...options, createIfMissing: false });
    assert.equal(reopened.info.bucket, bucket);
    await reopened.close();
  } finally {
    await server.close();
    await control.close();
    await origin.close();
  }
} finally {
  await rm(root, { force: true, recursive: true });
}
