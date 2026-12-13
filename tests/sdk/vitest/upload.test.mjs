import { test as base } from "vitest";
import { withS3Test } from "@mikrio/node/testing";
import { failure, upload } from "../dist/framework.mjs";

const test = base.extend({
  s3: async ({}, use) => {
    await withS3Test({ buckets: ["photos"] }, use);
  },
});

test("retries a rejected upload", async ({ s3 }) => {
  await upload(s3);
});

test("closes after an exception", failure);
