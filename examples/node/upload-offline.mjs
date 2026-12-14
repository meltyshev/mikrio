import {
  GetObjectCommand,
  PutObjectCommand,
  S3Client,
} from "@aws-sdk/client-s3";
import { S3Store } from "@mikrio/node";

const options = {
  directory: "./photo-outbox",
  bucket: "field-photos",
  region: "eu-west-1",
  expectedBucketOwner: "123456789012",
  writeMode: "WriteBack",
};

const initial = await S3Store.open(options);
await initial.close();

await using store = await S3Store.open({ ...options, offline: true });
const client = new S3Client(store.clientConfig());
const target = { Bucket: options.bucket, Key: "accepted/north/4217.txt" };

try {
  await client.send(new PutObjectCommand({ ...target, Body: "North ridge" }));

  const result = await client.send(new GetObjectCommand(target));
  console.log(await result.Body.transformToString());

  const page = await store.listDeliveries({ key: target.Key });
  console.log(page.items[0].state);
  console.log(`S3 requests: ${(await store.getCacheStats()).remoteRequests}`);
} finally {
  client.destroy();
}
