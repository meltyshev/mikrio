---
description: Retry a failed S3 upload and check the stored bytes with node:test.
---

# Test S3 retries in Node.js

Retry a failed S3 upload and check the stored bytes with `node:test`. The
experimental `@mikrio/node/testing` module starts a disposable S3 endpoint in
the current worker.

## Install the packages

Use Node.js 26 and [build the npm packages](../building.md#native-distributions)
for your platform. Keep only the wrapper and its matching native package in
`dist/`. From the repository root, install both archives and the AWS SDK in a
fresh project.

```sh
archives="$PWD/dist"
cd "$(mktemp -d)"
npm init -y
npm install --save-dev --save-exact --ignore-scripts --omit=optional \
  "$archives"/mikrio-node-*.tgz @aws-sdk/client-s3@3.1185.0
```

## Test the upload

Save this as [`test-s3-fixture.mjs`](../../examples/node/test-s3-fixture.mjs).
`clientConfig()` supplies the endpoint, region, credentials, and path-style
addressing. Set `maxAttempts: 1` so the SDK returns the first `SlowDown` error
to the test.

```javascript
--8<-- "examples/node/test-s3-fixture.mjs"
```

## Run the test

```sh
node --test test-s3-fixture.mjs
```

Expect one passing test. It checks the downloaded bytes and the two PUT
responses, 503 and 200. Consume the response body and destroy the client before
the callback returns. Await `withS3Test` so the runner sees any verification or
cleanup errors.

For CommonJS, use `require("@mikrio/node/testing")`. The
[Vitest fixture](../../tests/sdk/vitest/upload.test.mjs) and
[Jest tests](../../tests/sdk/jest/upload.test.mjs) use the same
[upload test](../../tests/sdk/node/src/framework.mts). See
[S3 failure scenarios](testing.md) for automatic retries and lost replies.
