import assert from "node:assert/strict";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { PutObjectCommand } from "@aws-sdk/client-s3";
import { withS3Test, type S3Test } from "@mikrio/node/testing";
import { client, readback, service } from "./scenario.mjs";

export async function upload(fixture: S3Test): Promise<void> {
  const sdk = client(fixture.clientConfig(), 1);
  const target = { Bucket: "photos", Key: "shared" };

  try {
    await fixture.arm({
      id: "transient",
      match: { operation: "PutObject", bucket: target.Bucket },
      action: { type: "fail", code: "SlowDown" },
    });

    await assert.rejects(
      sdk.send(new PutObjectCommand({ ...target, Body: "rejected" })),
      service("SlowDown", 503),
    );

    await sdk.send(new PutObjectCommand({ ...target, Body: "saved" }));
    assert.equal((await readback(sdk, target)).toString(), "saved");
    const page = await fixture.events({ operation: "PutObject" });

    assert.deepEqual(
      Array.from(page.items, (event) => event.status),
      [503, 200],
    );

    const directory = process.env["MIKRIO_TEST_RESULTS"];
    assert.ok(directory);

    await writeFile(
      join(directory, "upload.count"),
      String(page.items.length),
      {
        flag: "wx",
      },
    );
  } finally {
    sdk.destroy();
  }
}

export async function failure(): Promise<void> {
  let owner: S3Test | undefined;
  const error = new Error("application failed");

  await assert.rejects(
    withS3Test({}, async (fixture) => {
      owner = fixture;
      await fixture.verify();
      throw error;
    }),
    (actual) => actual === error,
  );

  const closed = owner;
  assert.ok(closed);
  await assert.rejects(closed.verify(), { code: "InvalidState", closed: true });
}
