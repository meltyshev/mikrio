---
description: Save a note in a local directory and print the stored text.
---

# Store and read an object in Node.js

Save a note in a local directory and print the stored text. The example uses ES
modules and `await using` to close the body and the store, including when a read
fails. Use Node.js 24.22.1 or newer on the supported 24.x line, or a supported
26.x release. Start in a fresh directory.

## Install the package

```sh
npm install @mikrio/node
```

npm installs the native package for your platform. Leave optional dependencies
enabled. See the [platform list](../../SUPPORT.md#platforms).

## Write and read the note

Save this as [`store-note.mjs`](../../examples/node/store-note.mjs).

```javascript
--8<-- "examples/node/store-note.mjs"
```

```sh
node store-note.mjs
```

The script prints `Hello from mikrio!` and leaves the note in `./storage`. The
read limit is in bytes. If your application already uses `S3Client`,
[connect it to the same store](javascript-s3.md#start-the-listener).
