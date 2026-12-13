import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { GetObjectCommand, PutObjectCommand } from "@aws-sdk/client-s3";
import { getSignedUrl } from "@aws-sdk/s3-request-presigner";
import { client, exercise } from "./scenario.mjs";
import type { Scenario } from "@mikrio/node/testing";

async function check(
  name: string,
  config: Parameters<typeof client>[0],
): Promise<void> {
  const attempts = ["automatic", "exhausted"].includes(name) ? 2 : 1;
  const writer = client(config, name === "default" ? null : attempts);
  const reader = client(config);

  try {
    await exercise(name, writer, reader);
  } finally {
    writer.destroy();
    reader.destroy();
  }
}

async function run(): Promise<void> {
  const name = process.argv[2];
  assert.ok(name);
  const input = readFileSync(0, "utf8");

  if (process.argv[3] === "embedded") {
    const { withS3Test } = await import("@mikrio/node/testing");
    const scenario = JSON.parse(input) as Scenario;

    const snapshot = await withS3Test({ scenario }, async (fixture) => {
      await check(name, fixture.clientConfig());

      return {
        ...(await fixture.events()),
        rules: (await fixture.verify()).rules,
      };
    });

    console.log(JSON.stringify(snapshot));
    return;
  }

  const { endpoint, region, credentials, pathStyle } = JSON.parse(input) as {
    endpoint: string;
    region: string;
    pathStyle: boolean;
    credentials: { accessKeyId: string; secretAccessKey: string };
  };

  const config = { endpoint, region, credentials, forcePathStyle: pathStyle };

  if (name !== "presign" && name !== "expiry") {
    await check(name, config);
    return;
  }

  const sdk = client(config);
  const target = { Bucket: "photos", Key: "signed" };

  try {
    const get = {
      url: await getSignedUrl(sdk, new GetObjectCommand(target), {
        expiresIn: name === "expiry" ? 2 : 60,
      }),
      headers: {},
    };

    if (name === "expiry") {
      console.log(JSON.stringify(get));
      return;
    }

    const put = {
      url: await getSignedUrl(
        sdk,
        new PutObjectCommand({
          ...target,
          Body: "signed",
          Metadata: { "write-id": "signed" },
        }),
        {
          expiresIn: 60,
          unhoistableHeaders: new Set(["x-amz-meta-write-id"]),
        },
      ),
      headers: { "x-amz-meta-write-id": "signed" },
    };

    console.log(JSON.stringify({ get, put }));
  } finally {
    sdk.destroy();
  }
}

try {
  await run();
} catch {
  process.exitCode = 1;
}
