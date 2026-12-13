import { test } from "@jest/globals";
import { withS3Test } from "@mikrio/node/testing";
import { failure, upload } from "../dist/framework.mjs";

test("retries a rejected upload", async () => {
  await withS3Test({ buckets: ["photos"] }, upload);
});

test("closes after an exception", failure);
