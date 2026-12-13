import assert from "node:assert/strict";
import { Agent } from "node:http";
import { test } from "node:test";
import {
  GetObjectCommand,
  PutObjectCommand,
  S3Client,
} from "@aws-sdk/client-s3";
import { withS3Test } from "@mikrio/node/testing";

await test("retry a rejected upload", async () => {
  await withS3Test({ buckets: ["photos"] }, async (fixture) => {
    const client = new S3Client({
      ...fixture.clientConfig(),
      maxAttempts: 1,
      requestHandler: { httpAgent: new Agent({ proxyEnv: {} }) },
    });

    try {
      await fixture.arm({
        id: "transient",
        match: { operation: "PutObject", bucket: "photos" },
        action: { type: "fail", code: "SlowDown" },
      });

      const target = { Bucket: "photos", Key: "cover.jpg" };

      const upload = () =>
        client.send(new PutObjectCommand({ ...target, Body: "photo" }));

      await assert.rejects(upload(), { name: "SlowDown" });
      await upload();
      const saved = await client.send(new GetObjectCommand(target));
      assert.equal(await saved.Body.transformToString(), "photo");

      const page = await fixture.events({ operation: "PutObject" });

      assert.deepEqual(
        page.items.map((item) => item.status),
        [503, 200],
      );
    } finally {
      client.destroy();
    }
  });
});
