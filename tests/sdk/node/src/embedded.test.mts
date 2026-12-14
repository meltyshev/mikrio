import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { Worker } from "node:worker_threads";
import {
  GetObjectCommand,
  HeadObjectCommand,
  PutObjectCommand,
  S3Client,
} from "@aws-sdk/client-s3";
import { S3Store } from "@mikrio/node";
import { withS3Test, type Scenario } from "@mikrio/node/testing";
import {
  client,
  conditionalWrite,
  multipart,
  readback,
  service,
} from "./scenario.mjs";

await test("an S3 client rejects a foreign bucket before origin dispatch", async () => {
  const directory = await mkdtemp(join(tmpdir(), "mikrio-s3-"));

  try {
    await using store = await S3Store.open({
      directory,
      bucket: "field-photos",
      region: "eu-west-1",
      expectedBucketOwner: "012345678901",
    });

    const sdk = new S3Client(store.clientConfig());

    try {
      await assert.rejects(
        sdk.send(
          new GetObjectCommand({
            Bucket: "another-bucket",
            Key: "originals/4217.jpg",
          }),
        ),
        { name: "AccessDenied" },
      );

      assert.equal((await store.getCacheStats()).remoteRequests, 0n);
    } finally {
      sdk.destroy();
    }
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

async function readScenario(name: string): Promise<Scenario> {
  const input = await readFile(`scenarios/${name}.json`, "utf8");
  return JSON.parse(input) as Scenario;
}

await test("the SDK rejects invalid settings and requests outside the fixture origin", async () => {
  await withS3Test({}, async (fixture) => {
    const config = fixture.clientConfig();

    for (const endpoint of [
      "",
      "http://127.0.0.1:0",
      "http://127.0.0.1:65536",
      "http://127.0.0.1:42/path",
      "http://127.0.0.1:42@outside.invalid",
      "https://127.0.0.1:42",
    ]) {
      assert.throws(() => client({ ...config, endpoint }));
    }

    const sdk = client(config);

    sdk.middlewareStack.add(
      (next) => async (args) => {
        const request = args.request as { port: number };
        request.port = 1;
        return next(args);
      },
      { step: "build", name: "changeOrigin" },
    );

    try {
      await assert.rejects(
        sdk.send(new HeadObjectCommand({ Bucket: "photos", Key: "object" })),
        /unexpected SDK destination/,
      );

      assert.equal((await fixture.events()).items.length, 0);
    } finally {
      sdk.destroy();
    }
  });
});

await test("rejection leaves no object and each explicit or SDK retry is observable", async () => {
  const scenario = await readScenario("retry");

  await withS3Test({ scenario }, async (fixture) => {
    const sdk = client(fixture.clientConfig());
    const retry = client(fixture.clientConfig(), 2);
    const target = { Bucket: "photos", Key: "cover.jpg" };

    try {
      const put = () =>
        new PutObjectCommand({
          ...target,
          Body: "body-sentinel",
          Metadata: { note: "metadata-sentinel" },
        });

      await assert.rejects(fixture.verify(), {
        code: "UnmetRules",
        closed: false,
      });

      await assert.rejects(sdk.send(put()), service("SlowDown", 503));

      await assert.rejects(
        sdk.send(new HeadObjectCommand(target)),
        service("NotFound", 404),
      );

      const result = await sdk.send(put());
      assert.equal((await readback(sdk, target)).toString(), "body-sentinel");

      const filter = {
        operation: "PutObject",
        bucket: "photos",
        key: "cover.jpg",
      };

      const page = await fixture.events({ ...filter, limit: 1 });
      const [first] = page.items;

      assert.deepEqual(
        [first?.status, first?.effect, first?.errorCode, first?.outcome],
        [503, "applied", "SlowDown", "NotCommitted"],
      );

      const rest = await fixture.events({ ...filter, after: page.next });
      assert.equal(rest.next, rest.through);
      assert.equal(rest.items[0]?.requestId, result.$metadata.requestId);

      assert.deepEqual(
        rest.items.map((event) => event.status),
        [200],
      );

      const [rule] = scenario.rules ?? [];
      assert.ok(rule);
      await fixture.arm({ ...rule, id: "automatic" });
      assert.equal((await retry.send(put())).$metadata.attempts, 2);

      assert.deepEqual(
        (await fixture.events(filter)).items.map((event) => event.status),
        [503, 200, 503, 200],
      );

      const verification = await fixture.verify();

      assert.deepEqual(
        verification.rules.map((rule) => [
          rule.id,
          rule.times,
          rule.claimed,
          rule.applied,
          rule.missed,
        ]),
        [
          ["transient", 1, 1, 1, 0],
          ["automatic", 1, 1, 1, 0],
        ],
      );

      assert.doesNotMatch(
        JSON.stringify([page, rest, verification]),
        /cover.jpg|body-sentinel|metadata-sentinel/,
      );
    } finally {
      sdk.destroy();
      retry.destroy();
    }
  });
});

await test("readback distinguishes a lost success from a competing write", async () => {
  for (const competing of [false, true]) {
    const options = competing
      ? { buckets: ["reports"] }
      : { scenario: await readScenario("lost-write") };

    await withS3Test(options, async (fixture) => {
      const writer = client(fixture.clientConfig());
      const reader = client(fixture.clientConfig());

      try {
        assert.equal(
          await conditionalWrite(writer, reader, competing),
          !competing,
        );

        const page = await fixture.events({ operation: "PutObject" });

        assert.deepEqual(
          page.items.map((event) => [
            event.status,
            event.delivery,
            event.outcome,
            event.errorCode,
          ]),
          [
            [
              200,
              competing ? "response" : "suppressed",
              "Committed",
              undefined,
            ],
            [412, "response", "NotCommitted", "PreconditionFailed"],
          ],
        );
      } finally {
        writer.destroy();
        reader.destroy();
      }
    });
  }
});

await test("multipart delays the first part, retries the third and loses completion", async () => {
  await withS3Test(
    { scenario: await readScenario("multipart") },
    async (fixture) => {
      const sdk = client(fixture.clientConfig());

      try {
        const uploadId = await multipart(sdk);
        const page = await fixture.events({ operation: "UploadPart" });

        const [delayed] = (await fixture.events({ ruleId: "pause-first" }))
          .items;

        assert.equal(delayed?.partNumber, 1);

        assert.ok(
          delayed.delayMs &&
            delayed.delayMs >= 250 &&
            delayed.durationMs >= delayed.delayMs,
        );

        assert.deepEqual(
          page.items
            .filter((item) => item.partNumber === 3)
            .map((item) => item.status),
          [503, 503, 200],
        );

        const completed = await fixture.events({
          operation: "CompleteMultipartUpload",
        });

        assert.deepEqual(
          completed.items.map((item) => [
            item.status,
            item.delivery,
            item.outcome,
          ]),
          [
            [200, "suppressed", "Committed"],
            [404, "response", "NotCommitted"],
          ],
        );

        assert.ok(!JSON.stringify([page, completed]).includes(uploadId));

        assert.deepEqual(
          (await fixture.verify()).rules.map((rule) => rule.applied),
          [1, 2, 1],
        );
      } finally {
        sdk.destroy();
      }
    },
  );
});

await test("workers keep independent SDK and fixture ownership", async () => {
  const workers = [1, 2].map(
    (id) =>
      new Worker(new URL("./fixture-worker.mjs", import.meta.url), {
        workerData: id,
      }),
  );

  try {
    const ready = Promise.all(
      workers.map(async (worker) => {
        const message: unknown[] = await once(worker, "message", {
          signal: AbortSignal.timeout(60000),
        });

        assert.deepEqual(message, ["ready"]);
      }),
    ).then(() => {
      for (const worker of workers) {
        worker.postMessage("read");
      }
    });

    const exits = workers.map((worker) => once(worker, "exit"));
    const [, ...codes] = await Promise.all([ready, ...exits]);
    assert.deepEqual(codes, [[0], [0]]);
  } finally {
    await Promise.all(workers.map((worker) => worker.terminate()));
  }
});
