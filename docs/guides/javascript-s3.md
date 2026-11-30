---
description: Read a note with the standard JavaScript S3 client.
---

# Connect the AWS SDK for JavaScript to a local S3 endpoint

Read a note with the standard JavaScript S3 client. A separate process serves
the directory over HTTP, so the client only needs the AWS SDK. This example uses
a local shell on macOS or Linux.

## Prepare an object

Run the [Python quickstart](python.md) in a new directory, or use the directory
from the [Node.js quickstart](node.md). Both create `notes/hello.txt`. Install
the [mikrio CLI archive for your platform](../operations.md#cli) and keep the
SQLite library beside the executable.

## Start the listener

From that working directory, run the following in the first terminal. Use a
private working directory. The readiness file contains temporary owner
credentials. Leave `mikrio_access_key_id` and `mikrio_secret_access_key` unset
so the CLI generates a key for this session.

```sh
umask 077
mikrio serve ./storage --port 0 --json > ready.json
```

Keep the process running. The CLI writes the assigned port, region, and
credentials to `ready.json`. In a second terminal in the same directory, install
the client.

```sh
npm install @aws-sdk/client-s3
```

## Read the note

Save this as [`read-s3.mjs`](../../examples/node/read-s3.mjs). The SDK signs the
request with the listener's key. `forcePathStyle` keeps the bucket name in the
path.

```javascript
--8<-- "examples/node/read-s3.mjs"
```

```sh
node read-s3.mjs
```

Expect `Hello from mikrio!`. Press Ctrl+C in the first terminal to close the
listener and expire the key. For a long-running application, issue a
[scoped application key](../operations.md#application-credentials).
