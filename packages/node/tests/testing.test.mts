import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile } from "node:fs/promises";
import { request } from "node:http";
import { createRequire } from "node:module";
import { join } from "node:path";
import { test } from "node:test";
import { inspect, promisify } from "node:util";
import { Worker } from "node:worker_threads";
import { Store } from "@mikrio/node";
import {
  S3TestError,
  startS3Test,
  withS3Test,
  type Rule,
  type Scenario,
  type S3TestOptions,
} from "@mikrio/node/testing";
import { closeFixture } from "./types.cjs";

const rule: Rule = {
  id: "unused",
  match: { operation: "PutObject", bucket: "photos", key: "key-sentinel" },
  action: { type: "delay", ms: 1 },
};

function failure(code: string, closed = false): (error: unknown) => boolean {
  return (error) => {
    assert.ok(error instanceof S3TestError);
    assert.equal(error.code, code);
    assert.equal(error.closed, closed);
    return true;
  };
}

await test("both module systems work without an installed SDK", async () => {
  const require = createRequire(import.meta.url);

  assert.throws(() => require.resolve("@aws-sdk/client-s3"), {
    code: "MODULE_NOT_FOUND",
  });

  const common =
    require("@mikrio/node/testing") as typeof import("@mikrio/node/testing");

  assert.equal(common.S3TestError, S3TestError);
  assert.deepEqual(await closeFixture(), { rules: [], closed: true });

  const value = await withS3Test(
    { scenario: { schemaVersion: 1 }, buckets: undefined, rules: undefined },
    async (fixture) => {
      assert.deepEqual(
        await fixture.events({ after: undefined, key: undefined }),
        await fixture.events(),
      );

      assert.deepEqual(await fixture.verify(), { closed: false, rules: [] });
      return 42;
    },
  );

  assert.equal(value, 42);

  for (const run of [
    () => {
      throw new RangeError("sync");
    },
    () => Promise.reject(new RangeError("async")),
  ]) {
    await assert.rejects(withS3Test({}, run), RangeError);

    await assert.rejects(
      withS3Test({ rules: [rule] }, run),
      (error: unknown) => {
        assert.ok(error instanceof AggregateError);
        assert.ok(error.errors[0] instanceof RangeError);
        assert.ok(failure("UnmetRules", true)(error.errors[1]));
        return true;
      },
    );
  }
});

await test("observations, credentials and shutdown are local to one fixture", async () => {
  const path = await mkdtemp(join(process.cwd(), "ordinary-"));
  await using store = await Store.open({ directory: path });
  await using listener = await store.listen();
  await using first = await startS3Test({ buckets: ["photos"] });
  await using peer = await startS3Test();
  const connection = first.connection;
  const settings = first.clientConfig();
  const snapshots = [first, connection, settings, settings.credentials];
  const display = inspect(snapshots) + JSON.stringify(snapshots);
  assert.ok(Object.isFrozen(connection));
  assert.ok(Object.isFrozen(connection.credentials));
  assert.match(connection.endpoint, /^http:\/\/127\.0\.0\.1:[1-9]\d*$/);
  assert.equal(connection.region, "us-east-1");
  assert.ok(connection.pathStyle && settings.forcePathStyle);
  assert.ok(!("maxAttempts" in settings));
  assert.notEqual(first.fixtureId, peer.fixtureId);

  assert.ok(
    connection.credentials.accessKeyId !==
      peer.connection.credentials.accessKeyId,
  );

  for (const value of [
    connection.endpoint,
    connection.credentials.accessKeyId,
    connection.credentials.secretAccessKey,
  ]) {
    assert.ok(value && !display.includes(value));
  }

  settings.credentials.secretAccessKey = "replaced";
  settings.endpoint = "replaced";

  assert.ok(
    first.clientConfig().credentials.secretAccessKey ===
      connection.credentials.secretAccessKey,
  );

  assert.ok(first.clientConfig().endpoint === connection.endpoint);

  assert.equal(
    (await fetch(listener.endpoint + "/photos", { method: "HEAD" })).status,
    404,
  );

  assert.equal((await first.events()).through, 0);

  for (let attempt = 0; attempt < 3; attempt++) {
    assert.equal(
      (await fetch(connection.endpoint + "/photos", { method: "HEAD" })).status,
      403,
    );
  }

  const page = await first.events({ limit: 1 });

  assert.deepEqual(
    [page.next, page.through, page.dropped, page.inFlight],
    [1, 3, 0, 0],
  );

  const [event] = page.items;
  assert.ok(event?.requestId);
  assert.ok(Object.isFrozen(page));
  assert.ok(Object.isFrozen(page.items));
  assert.ok(Object.isFrozen(event));

  assert.deepEqual(
    [event.seq, event.attempt, event.status, event.delivery],
    [1, 1, 403, "response"],
  );

  assert.equal(event.ruleId, undefined);

  assert.equal(
    (await first.events({ operation: event.operation, after: 1 })).items.length,
    2,
  );

  assert.equal((await first.events({ ruleId: "unused" })).next, 3);

  for (const filter of [
    { after: 4 },
    { limit: 0 },
    { key: "alone" },
    { operation: "typo" },
  ]) {
    await assert.rejects(first.events(filter), failure("InvalidRequest"));
  }

  const pathWithQuery =
    "/photos/key-sentinel?uploadId=upload-sentinel&X-Amz-Signature=presigned-sentinel";

  await fetch(connection.endpoint + pathWithQuery, { method: "HEAD" });
  const records = await first.events({ after: 3 });
  assert.equal(records.items.length, 1);

  assert.doesNotMatch(
    JSON.stringify(records),
    /key-sentinel|upload-sentinel|presigned-sentinel/,
  );

  const closed = first.close();
  assert.equal(first.close(), closed);
  await assert.rejects(first.verify(), { code: "InvalidState" });
  assert.deepEqual(await closed, { closed: true, rules: [] });
  assert.equal(await first.close(), await closed);
  await assert.rejects(first.verify(), failure("InvalidState", true));
  assert.ok(first.connection.endpoint === connection.endpoint);
  assert.equal((await peer.events()).through, 0);

  assert.equal(
    (await fetch(peer.connection.endpoint + "/photos", { method: "HEAD" }))
      .status,
    404,
  );

  assert.equal(
    (await fetch(listener.endpoint + "/photos", { method: "HEAD" })).status,
    404,
  );
});

await test("evicted cursors and in-flight verification carry structured details", async () => {
  await using fixture = await startS3Test({ buckets: ["photos"] });
  const bucket = fixture.connection.endpoint + "/photos";

  for (let i = 0; i < 1025; i++) {
    await fetch(bucket, { method: "HEAD" });
  }

  await assert.rejects(fixture.events({ ruleId: "unused" }), {
    code: "TraceGap",
    oldest: 2,
    closed: false,
  });

  const page = await fixture.events({ after: 1, limit: 1 });
  assert.deepEqual([page.dropped, page.next, page.through], [1, 2, 1025]);

  // Hold a preflight body after the listener has acknowledged the request.
  const pending = request(bucket + "/key-sentinel", {
    method: "OPTIONS",
    headers: {
      Origin: "http://localhost",
      "Access-Control-Request-Method": "GET",
      Expect: "100-continue",
      "Content-Length": "1",
    },
  });

  try {
    pending.flushHeaders();
    await once(pending, "continue");
    assert.equal((await fixture.events({ after: 1025 })).inFlight, 1);

    await assert.rejects(fixture.verify(), {
      code: "Busy",
      closed: false,
      inFlight: 1,
    });
  } finally {
    pending.on("error", () => undefined);
    pending.destroy();
  }
});

await test("parsed scenarios preserve all fields and registration is atomic", async () => {
  for (const name of ["retry", "multipart", "lost-write"]) {
    const scenario = JSON.parse(
      await readFile(`scenarios/${name}.json`, "utf8"),
    ) as Scenario;

    await assert.rejects(
      withS3Test({ scenario }, () => undefined),
      failure("UnmetRules", true),
    );
  }

  const cycle: Record<string, unknown> = {};
  cycle.self = cycle;
  const secret = "scenario-sentinel";
  let shared: unknown[] = [];

  for (let depth = 0; depth < 10; depth += 1) {
    shared = Array.from({ length: 8 }, () => shared);
  }

  const invalid = [
    null,
    undefined,
    true,
    NaN,
    Infinity,
    1.0000000000000002,
    Number.MAX_SAFE_INTEGER + 1,
    1n,
    secret,
    "\ud800",
    cycle,
    shared,
    Symbol("symbol"),
    () => 1,
    { toJSON: () => 1 },
  ];

  for (const value of invalid) {
    await assert.rejects(
      startS3Test({ scenario: { schemaVersion: value } } as S3TestOptions),
      failure("InvalidScenario", true),
    );
  }

  const scenario = { schemaVersion: 1 };

  const options = [
    { scenario, buckets: [] },
    { scenario, rules: [] },
    { scenario: { ...scenario, unknown: undefined } },
    { scenario: { ...scenario, buckets: undefined } },
    { unknown: undefined },
    { scenario: { ...scenario, [Symbol("unknown")]: 1 } },
    { buckets: ["photos", "photos"] },
    { buckets: ["xn--photos"] },
    { rules: Array(2) },
    { rules: Array.from({ length: 129 }, () => rule) },
    { buckets: null },
    {
      scenario: Object.defineProperty({ ...scenario }, "hidden", {
        value: true,
      }),
    },
  ];

  for (const input of options) {
    await assert.rejects(
      startS3Test(input as S3TestOptions),
      failure("InvalidScenario", true),
    );
  }

  const fixture = await startS3Test({ rules: [rule] });

  try {
    for (const change of [
      { times: null },
      { times: undefined },
      { times: true },
      { times: 1.5 },
      { extra: secret },
      { match: { ...rule.match, key: "é".repeat(513) } },
      { match: { ...rule.match, partNumber: 1 } },
      { action: { type: "delay", ms: 0.1 } },
    ]) {
      await assert.rejects(
        fixture.arm({ ...rule, ...change } as Rule),
        failure("InvalidScenario"),
      );
    }

    for (let i = 0; i < 127; i++) {
      await fixture.arm({ ...rule, id: `rule-${i}`, times: 1.0 });
    }

    await assert.rejects(fixture.arm(rule), failure("DuplicateRule"));

    await assert.rejects(
      fixture.arm({ ...rule, id: "extra" }),
      failure("InvalidScenario"),
    );

    for (let attempt = 0; attempt < 2; attempt++) {
      await assert.rejects(fixture.verify(), (error: unknown) => {
        assert.ok(error instanceof S3TestError);
        assert.equal(error.code, "UnmetRules");
        assert.equal(error.closed, false);
        assert.doesNotMatch(inspect(error), /key-sentinel|scenario-sentinel/);

        assert.deepEqual(
          error.rules?.map((item) => item.id),
          ["unused", ...Array.from({ length: 127 }, (_, i) => `rule-${i}`)],
        );

        return true;
      });
    }
  } finally {
    for (let attempt = 0; attempt < 2; attempt++) {
      await assert.rejects(fixture.close(), failure("UnmetRules", true));
    }
  }
});

await test(
  "worker fixtures cannot be cloned and terminate independently",
  { timeout: 60000 },
  async () => {
    await using fixture = await startS3Test();
    assert.throws(() => structuredClone(fixture), { name: "DataCloneError" });
    assert.throws(() => structuredClone(fixture, { transfer: [fixture] }));

    const worker = new Worker(
      `
        const { parentPort } = require("node:worker_threads");
        const { startS3Test } = require("@mikrio/node/testing");

        startS3Test().then((fixture) => {
          parentPort.once("message", () => fixture.close());
          parentPort.postMessage(fixture.connection.endpoint);
        });
      `,
      { eval: true },
    );

    try {
      const [endpoint] = (await once(worker, "message")) as unknown[];

      assert.ok(
        typeof endpoint === "string" &&
          endpoint !== fixture.connection.endpoint,
      );

      assert.throws(() => worker.postMessage(fixture), {
        name: "DataCloneError",
      });

      assert.equal(
        (await fetch(endpoint + "/photos", { method: "HEAD" })).status,
        404,
      );
    } finally {
      await worker.terminate();
    }

    assert.equal((await fixture.events()).through, 0);
  },
);

await test("failed removal keeps the callback error, frozen counts and retry handle", async () => {
  const root = await mkdtemp(join(process.cwd(), "private-path-"));

  const script = `
    import assert from "node:assert/strict";
    import { readdir, unlink, writeFile } from "node:fs/promises";
    import { join } from "node:path";
    import { S3TestError, withS3Test } from "@mikrio/node/testing";

    const root = process.env.TMPDIR;
    const rule = ${JSON.stringify(rule)};
    const primary = new Error("application");
    let retry;

    const run = withS3Test({ rules: [rule] }, async () => {
      const [directory] = await readdir(root);
      await writeFile(join(root, directory, "preserve"), "sentinel");
      throw primary;
    });

    await assert.rejects(run, (error) => {
      assert.ok(error instanceof AggregateError);
      assert.equal(error.errors[0], primary);
      const failure = error.errors[1];
      assert.ok(failure instanceof S3TestError);
      assert.equal(failure.code, "CleanupFailed");
      assert.equal(failure.closed, false);
      assert.equal(failure.verificationError, "UnmetRules");
      assert.equal(failure.rules[0].claimed, 0);
      assert.ok(!failure.message.includes(root));
      retry = failure.cleanup;
      return true;
    });

    const [directory] = await readdir(root);
    await unlink(join(root, directory, "preserve"));
    const closing = retry.close();
    assert.equal(retry.close(), closing);
    await assert.rejects(closing, { code: "UnmetRules", closed: true });
    await assert.rejects(retry.close(), { code: "UnmetRules", closed: true });
    assert.deepEqual(await readdir(root), []);
  `;

  const output = await promisify(execFile)(
    process.execPath,
    ["--input-type=module", "--eval", script],
    {
      env: { ...process.env, TMPDIR: root, TEMP: root, TMP: root },
      timeout: 30000,
    },
  );

  assert.equal(output.stderr, "");
});
