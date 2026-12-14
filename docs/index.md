---
template: splash
hero: {}
description:
  Store objects on your own machine, run a local S3 endpoint, or work offline
  with an existing S3 bucket.
---

# Embedded object storage

## Choose a quickstart

- [Python](guides/python.md) Save a note and read it in a second process.
- [Node.js](guides/node.md) Write a buffer and print the stored text.
- [Rust](guides/rust.md) Embed a store in an async application.
- [C](guides/c.md) Link the native library and open a store.

## Use an S3 client

[Test uploads locally with boto3](guides/boto3.md) or
[read a stored object with the AWS SDK for JavaScript](guides/javascript-s3.md).
Both clients use the same data as the native APIs.

To check how your client handles a rejected upload or a lost reply,
[test S3 failures locally](guides/testing.md).

## Work with an existing S3 bucket

- [Cache an object with boto3](guides/s3-cache.md) and pin it for offline use.
- [Queue an upload offline in Node.js](guides/offline-upload.md) and deliver it
  when you reconnect.

## Work with files

- [Upload a browser file with a presigned URL](guides/browser-upload.md).
- [Stream a large file in Python](guides/stream-file.md).
- [Upload a large file in parts with boto3](guides/multipart.md).
- [Write an object only if its key is free](guides/conditional-write.md).

## Run a store

Keep the managed directory on a local filesystem. Several processes on one host
can open it. Clients on other machines can connect to a local `Store` through
HTTP. For deployment, see
[application credentials, HTTPS, and offline backups](operations.md).

Check the [supported S3 operations](compatibility.md) before connecting an
existing application. The [API guide](api.md) covers resource ownership,
cancellation, and errors across language bindings.
