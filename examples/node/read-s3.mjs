import { readFile } from "node:fs/promises";
import { GetObjectCommand, S3Client } from "@aws-sdk/client-s3";

const ready = JSON.parse(await readFile("ready.json", "utf8"));

if (ready.schemaVersion !== 1) {
  throw new Error("Unsupported CLI output format");
}

if (ready.event !== "ready" || !ready.credentials) {
  throw new Error("Start the local listener with generated credentials");
}

const client = new S3Client({
  endpoint: ready.endpoint,
  region: ready.region,
  credentials: ready.credentials,
  forcePathStyle: true,
});

try {
  const request = new GetObjectCommand({ Bucket: "notes", Key: "hello.txt" });
  const result = await client.send(request);
  const message = await result.Body.transformToString();

  console.log(message);
} finally {
  client.destroy();
}
