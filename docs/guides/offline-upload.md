---
description: Save a field note offline and deliver it to S3 after reconnecting.
---

# Queue an S3 upload offline in Node.js

Save a field note offline and deliver it to S3 after reconnecting. In
[write-back mode](../api.md#write-back-and-offline-access), an ordinary SDK PUT
saves the note in a local directory. You can read it immediately and exit the
program before uploading it.

## Install the packages

Use Node.js 26 and [build the npm packages](../building.md#native-distributions)
for your platform. To deliver the note to S3, also build the CLI archive and
[install it on your PATH](../operations.md#cli).

Check that the only npm archives in `dist/` are the wrapper and its matching
native package. From the repository root, install both archives and the AWS SDK
in a new private directory.

```sh
archives="$PWD/dist"
mkdir -m 700 "$HOME/field-notes"
cd "$HOME/field-notes"
npm init -y
npm install --save-exact --ignore-scripts --omit=optional \
  "$archives"/mikrio-node-*.tgz @aws-sdk/client-s3@3.1185.0
```

## Save and read the note

Save this as [`upload-offline.mjs`](../../examples/node/upload-offline.mjs). You
can run it with the sample settings without an AWS account. To deliver the note
later, set the bucket, region, and 12-digit bucket owner account ID before the
first run. Choose a new key in a prefix reserved for these uploads.

The first open creates `photo-outbox` without contacting S3. The second opens it
offline. Both use the same write mode.

```javascript
--8<-- "examples/node/upload-offline.mjs"
```

```sh
node upload-offline.mjs
```

Expect three lines.

```text
North ridge
Pending
S3 requests: 0
```

`Pending` means mikrio has saved the note locally. Keep `photo-outbox` intact.
It holds the note and its delivery receipt after the program exits.

## Deliver the note

Skip this step if you used the sample bucket. Once you're back online, configure
your AWS credentials and start a
[delivery worker](../operations.md#delivery-worker) from `field-notes`.

```sh
mikrio delivery run ./photo-outbox
```

In another terminal in `field-notes`, wait up to 30 seconds and check the
receipt. Use the same key as in the script.

```sh
mikrio delivery flush ./photo-outbox --timeout-ms 30000 --json
mikrio delivery list ./photo-outbox --key accepted/north/4217.txt --json
```

Look for `Confirmed` on the receipt. Press Ctrl+C to stop the worker. If another
object occupies the key, mikrio preserves it and keeps the local note for
recovery. See [delivery recovery](../operations.md#recover-a-delivery) before
retrying.

To read an existing S3 object offline, [pin a copy](s3-cache.md).
