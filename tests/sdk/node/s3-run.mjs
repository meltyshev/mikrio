// Reject any non-loopback target before the SDK transport can connect.
import assert from "node:assert/strict";
import { GetObjectCommand, S3Client } from "@aws-sdk/client-s3";
import { Upload } from "@aws-sdk/lib-storage";

const client = new S3Client({ forcePathStyle: true });
const endpoint = new URL(process.env.AWS_ENDPOINT_URL_S3);
assert.equal(endpoint.hostname, "127.0.0.1");

client.middlewareStack.add(
  (next) => async (args) => {
    assert.equal(args.request.hostname, endpoint.hostname);
    assert.equal(String(args.request.port), endpoint.port);
    return next(args);
  },
  { step: "finalizeRequest", name: "checkLoopback" },
);

try {
  const request = new GetObjectCommand({
    Bucket: "another-bucket",
    Key: "probe",
  });

  await assert.rejects(client.send(request), { name: "AccessDenied" });

  if (process.argv.includes("--write-mode")) {
    const params = { Bucket: "field-photos", Key: "node/large" };
    const data = Buffer.alloc(9 << 20, 42);

    if (process.argv.includes("--no-worker")) {
      await new Upload({ client, params: { ...params, Body: data } }).done();
    }

    const result = await client.send(new GetObjectCommand(params));

    assert.deepEqual(
      Buffer.from(await result.Body.transformToByteArray()),
      data,
    );
  }
} finally {
  client.destroy();
}
