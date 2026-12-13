import assert from "node:assert/strict";
import { EventEmitter, once } from "node:events";
import { Agent } from "node:http";
import { Readable } from "node:stream";
import { crc32 } from "node:zlib";
import {
  AbortMultipartUploadCommand,
  CompleteMultipartUploadCommand,
  CreateMultipartUploadCommand,
  DeleteObjectCommand,
  GetObjectCommand,
  HeadObjectCommand,
  ListBucketsCommand,
  ListMultipartUploadsCommand,
  ListPartsCommand,
  PutObjectCommand,
  S3Client,
  S3ServiceException,
  UploadPartCommand,
} from "@aws-sdk/client-s3";
import { Upload } from "@aws-sdk/lib-storage";

export function client(
  config: {
    endpoint: string;
    region: string;
    forcePathStyle: boolean;
    credentials: { accessKeyId: string; secretAccessKey: string };
  },
  maxAttempts: number | null = 1,
): S3Client {
  assert.ok(config.region === "us-east-1" && config.forcePathStyle === true);

  assert.ok(
    config.credentials.accessKeyId && config.credentials.secretAccessKey,
  );

  assert.ok(/^http:\/\/127\.0\.0\.1:[1-9]\d*$/.test(config.endpoint));
  const origin = new URL(config.endpoint);

  const sdk = new S3Client({
    ...config,
    ...(maxAttempts === null ? {} : { maxAttempts }),
    requestHandler: { httpAgent: new Agent({ keepAlive: true, proxyEnv: {} }) },
  });

  sdk.middlewareStack.add(
    (next, context) => async (args) => {
      const request = args.request as {
        protocol: string;
        hostname: string;
        port?: number;
        query?: Record<string, string>;
      };

      assert.ok(
        request.protocol === origin.protocol &&
          request.hostname === origin.hostname &&
          (request.port ?? 80) === Number(origin.port || 80),
        "unexpected SDK destination",
      );

      if (context.commandName === "PutObjectCommand") {
        assert.equal(request.query?.["x-id"], "PutObject");
      }

      return next(args);
    },
    { step: "finalizeRequest", name: "checkOrigin", priority: "low" },
  );

  return sdk;
}

export function service(
  code: string,
  status: number,
): (error: unknown) => boolean {
  return (error) => {
    assert.ok(error instanceof S3ServiceException);
    assert.equal(error.name, code);
    assert.equal(error.$metadata.httpStatusCode, status);
    return true;
  };
}

function lost(error: unknown): boolean {
  assert.ok(error instanceof Error && !(error instanceof S3ServiceException));
  assert.ok(!("$response" in error));

  const metadata = "$metadata" in error ? error.$metadata : undefined;

  if (metadata && typeof metadata === "object") {
    assert.ok(!("httpStatusCode" in metadata));
  }

  assert.ok(
    "code" in error && ["ECONNRESET", "EPIPE"].includes(String(error.code)),
  );

  return true;
}

export async function readback(
  sdk: S3Client,
  target: { Bucket: string; Key: string },
): Promise<Buffer> {
  const response = await sdk.send(new GetObjectCommand(target));
  assert.ok(response.Body);
  return Buffer.from(await response.Body.transformToByteArray());
}

export async function conditionalWrite(
  writer: S3Client,
  reader: S3Client,
  competing: boolean,
): Promise<boolean> {
  const target = { Bucket: "reports", Key: "42" };

  function put(client: S3Client, id: string) {
    return client.send(
      new PutObjectCommand({
        ...target,
        IfNoneMatch: "*",
        Body: "writer-" + id,
        Metadata: { "write-id": id },
      }),
    );
  }

  if (competing) {
    await put(reader, "B");
  } else {
    await assert.rejects(put(writer, "A"), lost);
  }

  await assert.rejects(put(writer, "A"), service("PreconditionFailed", 412));
  const head = await reader.send(new HeadObjectCommand(target));
  const id = head.Metadata?.["write-id"];
  assert.equal(id, competing ? "B" : "A");
  assert.equal((await readback(reader, target)).toString(), "writer-" + id);
  return id === "A";
}

export async function multipart(sdk: S3Client): Promise<string> {
  const target = { Bucket: "photos", Key: "video.mp4" };

  const created = await sdk.send(
    new CreateMultipartUploadCommand({
      ...target,
      ChecksumAlgorithm: "CRC32",
      ChecksumType: "COMPOSITE",
    }),
  );

  assert.ok(created.UploadId);
  const upload = { ...target, UploadId: created.UploadId };
  const size = 5 * 1024 * 1024;
  const bodies = [Buffer.alloc(size, 1), Buffer.alloc(size, 2), Buffer.of(3)];

  async function part(PartNumber: number) {
    const Body = bodies[PartNumber - 1];
    assert.ok(Body);

    const response = await sdk.send(
      new UploadPartCommand({
        ...upload,
        PartNumber,
        Body,
        ChecksumAlgorithm: "CRC32",
      }),
    );

    const checksum = Buffer.alloc(4);
    checksum.writeUInt32BE(crc32(Body));
    assert.ok(response.ETag);
    assert.equal(response.ChecksumCRC32, checksum.toString("base64"));

    return {
      PartNumber,
      ETag: response.ETag,
      ChecksumCRC32: response.ChecksumCRC32,
    };
  }

  const start = performance.now();
  const parts = await Promise.all([part(1), part(2)]);
  assert.ok(performance.now() - start >= 250);
  await assert.rejects(part(3), service("SlowDown", 503));
  await assert.rejects(part(3), service("SlowDown", 503));
  parts.push(await part(3));

  const complete = () =>
    sdk.send(
      new CompleteMultipartUploadCommand({
        ...upload,
        MultipartUpload: { Parts: parts },
      }),
    );

  await assert.rejects(complete(), lost);
  const expected = Buffer.concat(bodies);
  assert.ok((await readback(sdk, target)).equals(expected));

  const remaining = await sdk.send(
    new ListMultipartUploadsCommand({ Bucket: target.Bucket }),
  );

  assert.equal(remaining.Uploads?.length ?? 0, 0);
  await assert.rejects(complete(), service("NoSuchUpload", 404));
  assert.ok((await readback(sdk, target)).equals(expected));
  return created.UploadId;
}

async function conditions(writer: S3Client, reader: S3Client): Promise<void> {
  const target = { Bucket: "photos", Key: "conditional" };
  const start = new EventEmitter();

  const write = async (sdk: S3Client, id: string) => {
    await once(start, "start");

    return sdk.send(
      new PutObjectCommand({
        ...target,
        Body: id,
        Metadata: { "write-id": id },
        IfNoneMatch: "*",
      }),
    );
  };

  const first = write(writer, "A");
  const second = write(reader, "B");
  start.emit("start");
  const results = await Promise.allSettled([first, second]);

  assert.equal(
    results.filter((result) => result.status === "fulfilled").length,
    1,
  );

  const winner = results[0]?.status === "fulfilled" ? "A" : "B";
  const failed = results.find((result) => result.status === "rejected");
  assert.ok(failed && service("PreconditionFailed", 412)(failed.reason));

  await assert.rejects(
    writer.send(
      new PutObjectCommand({ ...target, IfMatch: '"stale"', Body: "changed" }),
    ),
    service("PreconditionFailed", 412),
  );

  const head = await reader.send(new HeadObjectCommand(target));
  assert.equal(head.Metadata?.["write-id"], winner);
  assert.equal((await readback(reader, target)).toString(), winner);
  await writer.send(new DeleteObjectCommand(target));

  await writer.send(
    new PutObjectCommand({ ...target, Body: "new", IfNoneMatch: "*" }),
  );
}

async function integrity(writer: S3Client, reader: S3Client): Promise<void> {
  const target = { Bucket: "photos", Key: "transfer" };
  const parts = [Buffer.alloc(5 * 1024 * 1024, 1), Buffer.from("last")];

  const upload = new Upload({
    client: writer,
    params: { ...target, Body: Readable.from(parts) },
    queueSize: 1,
  });

  await upload.done();
  assert.ok((await readback(reader, target)).equals(Buffer.concat(parts)));

  await assert.rejects(
    writer.send(
      new PutObjectCommand({
        ...target,
        Body: "changed",
        ChecksumCRC32: "AAAAAA==",
      }),
    ),
    service("BadDigest", 400),
  );

  assert.ok((await readback(reader, target)).equals(Buffer.concat(parts)));

  const partial = await reader.send(
    new GetObjectCommand({ ...target, Range: "bytes=-4" }),
  );

  assert.equal(await partial.Body?.transformToString(), "last");
}

async function lostParts(sdk: S3Client): Promise<void> {
  const target = { Bucket: "photos", Key: "parts" };

  const create = () =>
    sdk.send(
      new CreateMultipartUploadCommand({
        ...target,
        ChecksumAlgorithm: "CRC32",
      }),
    );

  const pending = async () =>
    (await sdk.send(new ListMultipartUploadsCommand({ Bucket: target.Bucket })))
      .Uploads ?? [];

  await assert.rejects(create(), lost);
  const stranded = await pending();
  assert.ok(stranded.length === 1 && stranded[0]?.UploadId);

  await sdk.send(
    new AbortMultipartUploadCommand({
      ...target,
      UploadId: stranded[0].UploadId,
    }),
  );

  assert.equal((await pending()).length, 0);
  const { UploadId } = await create();
  assert.ok(UploadId);
  const upload = { ...target, UploadId };

  const part = (Body: string) =>
    sdk.send(
      new UploadPartCommand({
        ...upload,
        PartNumber: 1,
        Body,
        ChecksumAlgorithm: "CRC32",
      }),
    );

  await assert.rejects(part("original"), lost);
  const before = (await sdk.send(new ListPartsCommand(upload))).Parts;

  assert.ok(
    before?.length === 1 &&
      before[0]?.PartNumber === 1 &&
      before[0].ChecksumCRC32,
  );

  const reply = await part("replacement");
  const after = (await sdk.send(new ListPartsCommand(upload))).Parts;

  assert.ok(
    after?.length === 1 &&
      after[0]?.PartNumber === 1 &&
      reply.ChecksumCRC32 &&
      after[0].ChecksumCRC32 === reply.ChecksumCRC32 &&
      reply.ChecksumCRC32 !== before[0].ChecksumCRC32,
  );

  await assert.rejects(
    sdk.send(new HeadObjectCommand(target)),
    service("NotFound", 404),
  );

  await sdk.send(new AbortMultipartUploadCommand(upload));
  assert.equal((await pending()).length, 0);
}

async function framing(writer: S3Client, reader: S3Client): Promise<void> {
  const target = { Bucket: "photos", Key: "retry" };

  const put = () =>
    writer.send(new PutObjectCommand({ ...target, Body: "retry" }));

  await assert.rejects(put(), service("InternalError", 500));

  await assert.rejects(
    reader.send(new HeadObjectCommand(target)),
    service("NotFound", 404),
  );

  await put();
  assert.equal((await readback(reader, target)).toString(), "retry");

  await assert.rejects(
    writer.send(new HeadObjectCommand({ ...target, Key: "head" })),
    (error: unknown) =>
      error instanceof S3ServiceException &&
      error.$metadata.httpStatusCode === 503,
  );

  for (const Key of ["continue", "immediate"]) {
    const command = new PutObjectCommand({
      ...target,
      Key,
      Body: Buffer.alloc(5 << 20),
    });

    command.middlewareStack.add(
      (next) => async (args) => {
        const { headers } = args.request as { headers: Record<string, string> };
        delete headers["Expect"];
        delete headers["expect"];

        if (Key === "continue") {
          headers["expect"] = "100-continue";
        }

        return next(args);
      },
      { step: "build", priority: "low", name: "uploadFraming" },
    );

    await assert.rejects(writer.send(command), service("SlowDown", 503));

    await assert.rejects(
      reader.send(new HeadObjectCommand({ ...target, Key })),
      service("NotFound", 404),
    );
  }
}

export async function exercise(
  name: string,
  writer: S3Client,
  reader: S3Client,
): Promise<void> {
  switch (name) {
    case "conflict":
      assert.equal(await conditionalWrite(writer, reader, true), false);
      break;
    case "exhausted": {
      const target = { Bucket: "photos", Key: "cover.jpg" };

      await assert.rejects(
        writer.send(new PutObjectCommand({ ...target, Body: "retry" })),
        service("InternalError", 500),
      );

      await assert.rejects(
        reader.send(new HeadObjectCommand(target)),
        service("NotFound", 404),
      );

      break;
    }
    case "framing":
      await framing(writer, reader);
      break;
    case "clean":
      assert.equal(
        (await writer.send(new ListBucketsCommand({}))).Buckets?.length,
        0,
      );

      break;
    case "default":
    case "automatic":
    case "retry": {
      const target = { Bucket: "photos", Key: "cover.jpg" };

      const put = () =>
        writer.send(new PutObjectCommand({ ...target, Body: "retry" }));

      if (name === "retry") {
        await assert.rejects(put(), service("SlowDown", 503));

        await assert.rejects(
          reader.send(new HeadObjectCommand(target)),
          service("NotFound", 404),
        );
      }

      await put();
      assert.equal((await readback(reader, target)).toString(), "retry");
      break;
    }
    case "lost-write":
      assert.ok(await conditionalWrite(writer, reader, false));
      break;
    case "integrity":
      await integrity(writer, reader);
      break;
    case "conditions":
      await conditions(writer, reader);
      break;
    case "lost-parts":
      await lostParts(writer);
      break;
    case "multipart":
      await multipart(writer);
      break;
    default:
      throw new Error("unknown scenario");
  }
}
