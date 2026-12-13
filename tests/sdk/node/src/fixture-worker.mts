import assert from "node:assert/strict";
import { once } from "node:events";
import { parentPort, workerData } from "node:worker_threads";
import { PutObjectCommand } from "@aws-sdk/client-s3";
import { withS3Test } from "@mikrio/node/testing";
import { client, readback } from "./scenario.mjs";

const port = parentPort;
assert.ok(port);
const body = Buffer.of(Number(workerData));

await withS3Test({ buckets: ["photos"] }, async (fixture) => {
  const sdk = client(fixture.clientConfig());
  const target = { Bucket: "photos", Key: "shared" };

  try {
    await sdk.send(new PutObjectCommand({ ...target, Body: body }));
    const release = once(port, "message");
    port.postMessage("ready");
    await release;
    assert.ok((await readback(sdk, target)).equals(body));

    assert.equal(
      (await fixture.events({ operation: "PutObject" })).items.length,
      1,
    );
  } finally {
    sdk.destroy();
  }
});
