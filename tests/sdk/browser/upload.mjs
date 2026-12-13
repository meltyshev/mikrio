import assert from "node:assert/strict";
import { once } from "node:events";
import { Agent, createServer } from "node:http";
import {
  GetObjectCommand,
  HeadObjectCommand,
  PutBucketCorsCommand,
  PutObjectCommand,
  S3Client,
} from "@aws-sdk/client-s3";
import { getSignedUrl } from "@aws-sdk/s3-request-presigner";
import { Store } from "@mikrio/node";
import { withS3Test } from "@mikrio/node/testing";
import { chromium } from "playwright";
import { loadConfig } from "../dist/src/config.mjs";
import { initializeLocal } from "../dist/src/local.mjs";
import { PostDemo } from "../dist/src/post-demo.mjs";
import { S3Storage } from "../dist/src/storage.mjs";

async function serve() {
  const server = createServer((_, response) => {
    response.writeHead(200, {
      "Content-Type": "text/html",
      "Content-Security-Policy":
        "default-src 'none'; connect-src http://127.0.0.1:*",
    });

    response.end("<!doctype html><title>Upload</title>");
  });

  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server;
}

async function pageAt(browser, server) {
  const page = await browser.newPage();
  await page.goto("http://127.0.0.1:" + server.address().port);
  return page;
}

function client({ endpoint, region, credentials, forcePathStyle }) {
  assert.match(endpoint, /^http:\/\/127\.0\.0\.1:[1-9]\d*$/);
  assert.equal(region, "us-east-1");
  assert.ok(credentials.accessKeyId && credentials.secretAccessKey);
  assert.equal(forcePathStyle, true);

  return new S3Client({
    endpoint,
    region,
    credentials,
    forcePathStyle,
    maxAttempts: 1,
    requestHandler: { httpAgent: new Agent({ proxyEnv: {} }) },
  });
}

async function readback(config, target, expected) {
  const reader = client(config);

  try {
    const response = await reader.send(new GetObjectCommand(target));
    assert.equal(await response.Body.transformToString(), expected);
  } finally {
    reader.destroy();
  }
}

async function put(page, url) {
  return page.evaluate(async (url) => {
    try {
      const response = await fetch(url, {
        method: "PUT",
        headers: { "x-amz-meta-write-id": "signed" },
        body: "signed",
        redirect: "error",
      });

      return {
        status: response.status,
        tag: response.headers.get("etag"),
        id: response.headers.get("x-amz-request-id"),
      };
    } catch (error) {
      return { error: error.name };
    }
  }, url);
}

async function cors(browser, allowed) {
  await using other = await serve();
  const denied = await pageAt(browser, other);
  const target = { Bucket: "photos", Key: "signed" };

  return withS3Test({ buckets: [target.Bucket] }, async (fixture) => {
    const sdk = client(fixture.clientConfig());

    try {
      await sdk.send(
        new PutBucketCorsCommand({
          Bucket: target.Bucket,
          CORSConfiguration: {
            CORSRules: [
              {
                AllowedOrigins: [new URL(allowed.url()).origin],
                AllowedMethods: ["PUT", "GET"],
                AllowedHeaders: ["content-type", "x-amz-meta-write-id"],
                ExposeHeaders: ["ETag", "x-amz-request-id"],
              },
            ],
          },
        }),
      );

      const url = await getSignedUrl(
        sdk,
        new PutObjectCommand({
          ...target,
          Body: "signed",
          Metadata: { "write-id": "signed" },
        }),
        { expiresIn: 60, unhoistableHeaders: new Set(["x-amz-meta-write-id"]) },
      );

      const get = await getSignedUrl(sdk, new GetObjectCommand(target), {
        expiresIn: 60,
      });

      await fixture.arm({
        id: "upload",
        match: {
          operation: "PutObject",
          bucket: target.Bucket,
          key: target.Key,
        },
        action: { type: "delay", ms: 1 },
      });

      const before = await fixture.events();
      assert.deepEqual(await put(denied, url), { error: "TypeError" });
      const blocked = await fixture.events({ after: before.next });

      assert.deepEqual(
        blocked.items.map((item) => [item.operation, item.status, item.ruleId]),
        [["Options", 403, undefined]],
      );

      await assert.rejects(sdk.send(new HeadObjectCommand(target)), {
        name: "NotFound",
      });

      const after = await fixture.events();
      const saved = await put(allowed, url);
      assert.equal(saved.status, 200);
      assert.ok(saved.id && saved.tag);

      const downloaded = await allowed.evaluate(async (url) => {
        const response = await fetch(url, { redirect: "error" });

        return {
          status: response.status,
          tag: response.headers.get("etag"),
          body: await response.text(),
        };
      }, get);

      assert.deepEqual(downloaded, {
        status: 200,
        tag: saved.tag,
        body: "signed",
      });

      const accepted = await fixture.events({ after: after.next });

      assert.deepEqual(
        accepted.items.map((item) => [
          item.operation,
          item.status,
          item.ruleId,
        ]),
        [
          ["Options", 200, undefined],
          ["PutObject", 200, "upload"],
          ["GetObject", 200, undefined],
        ],
      );

      assert.equal(accepted.items[1].requestId, saved.id);
      assert.equal(accepted.items[1].effect, "applied");
      await readback(fixture.clientConfig(), target, "signed");
      return blocked.items.length + accepted.items.length;
    } finally {
      sdk.destroy();
    }
  });
}

async function formPost(page) {
  const origin = new URL(page.url()).origin;
  const config = await loadConfig(await initializeLocal("application"));
  const { bucket, prefix } = config.postDemo;
  await using store = await Store.open({ directory: config.local.directory });

  await store.putBucketCors({
    bucket,
    corsRules: [
      {
        allowedOrigins: [origin],
        allowedMethods: ["POST"],
        allowedHeaders: ["content-type"],
        exposeHeaders: ["ETag"],
      },
    ],
  });

  await using listener = await store.listen({ host: "127.0.0.1", port: 0 });

  const storage = new S3Storage({
    ...config.storage,
    endpoint: listener.endpoint,
  });

  try {
    const demo = new PostDemo(storage, bucket, prefix, origin, true);
    const { form, maxFileBytes } = await demo.issue("browser", {});
    assert.equal(new URL(form.url).origin, listener.endpoint);
    let attempts = 0;

    page.on("request", (request) => {
      if (request.method() === "POST" && request.url() === form.url) {
        attempts++;
      }
    });

    // Only the issued form and its public size limit cross into the page.
    const results = await page.evaluate(
      async ({ form, maxFileBytes }) => {
        const results = [];

        for (const payload of ["signed", "x".repeat(maxFileBytes + 1)]) {
          const data = new FormData();

          for (const [name, value] of Object.entries(form.fields)) {
            data.append(name, value);
          }

          data.append("file", new Blob([payload]), "upload.txt");

          const response = await fetch(form.url, {
            method: "POST",
            body: data,
            redirect: "error",
          });

          results.push([
            response.status,
            (await response.text()).includes("<Code>EntityTooLarge</Code>"),
          ]);
        }

        return results;
      },
      { form, maxFileBytes },
    );

    assert.deepEqual(results, [
      [201, false],
      [400, true],
    ]);

    await readback(
      {
        endpoint: listener.endpoint,
        region: listener.region,
        credentials: config.storage.backend,
        forcePathStyle: true,
      },
      { Bucket: bucket, Key: form.fields.key },
      "signed",
    );

    return attempts;
  } finally {
    await storage.close();
  }
}

const scenario = process.argv[2];
assert.ok(scenario === "cors" || scenario === "form-post");

await using server = await serve();
const browser = await chromium.launch({ args: ["--no-proxy-server"] });

try {
  const page = await pageAt(browser, server);

  const actual =
    scenario === "cors" ? await cors(browser, page) : await formPost(page);

  console.log(JSON.stringify({ actual, browser: browser.version() }));
} finally {
  await browser.close();
}
