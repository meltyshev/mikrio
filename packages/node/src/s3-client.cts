import { Readable } from "node:stream";
import { inspect } from "node:util";
import { fromNative, type ObjectBody } from "./body.cjs";
import { Call } from "./calls.cjs";
import { source } from "./inputs.cjs";
import { transfer } from "./upload.cjs";
import { storageError } from "./errors.cjs";
import type { NativeS3Client } from "./native.cjs";

interface SignedRequest {
  protocol: string;
  hostname: string;
  port?: number | undefined;
  method: string;
  path: string;
  query: Record<string, string | string[] | null>;
  headers: Record<string, string>;
  body?: unknown;
}

function encode(value: string): string {
  return encodeURIComponent(value).replace(
    /[!'()*]/g,
    (char) => "%" + char.charCodeAt(0).toString(16).toUpperCase(),
  );
}

// Smithy supplies an escaped path and decoded query values. URL parsing here
// would silently collapse dot segments in object keys.
function target(request: SignedRequest): string {
  const fields: string[] = [];

  for (const [name, values] of Object.entries(request.query)) {
    for (const value of Array.isArray(values) ? values : [values]) {
      fields.push(
        value === null ? encode(name) : encode(name) + "=" + encode(value),
      );
    }
  }

  const query = fields.length === 0 ? "" : "?" + fields.join("&");
  return request.protocol + "//" + request.hostname + request.path + query;
}

function stream(cursor: ObjectBody, signal: AbortSignal): Readable {
  return new Readable({
    signal,
    read(size) {
      cursor.readChunk({ maxBytes: size }).then(
        (chunk) => this.push(chunk),
        (error: Error) => this.destroy(error),
      );
    },
    destroy(error, done) {
      cursor.close().then(
        () => done(error),
        (cleanup: Error) => done(error ?? cleanup),
      );
    },
  });
}

function aborted(): Error {
  const error = new Error("S3 request aborted");
  error.name = "AbortError";
  return error;
}

/** Redact both the config and credentials when logged separately. */
export function privateSettings<T extends object>(settings: T): T {
  const redacted = () => "[REDACTED]";

  return Object.defineProperties(settings, {
    [inspect.custom]: { value: redacted },
    toJSON: { value: redacted },
  });
}

export function clientConfig(client: NativeS3Client, region: string) {
  const lifetime = new AbortController();

  const credentials = privateSettings({
    accessKeyId: client.accessKeyId,
    secretAccessKey: client.secretAccessKey,
  });

  return privateSettings({
    region,
    endpoint: client.endpoint,
    forcePathStyle: true,
    maxAttempts: 1,
    credentials,
    requestHandler: {
      destroy() {
        lifetime.abort();
      },
      httpHandlerConfigs() {
        return {};
      },
      updateHttpClientConfig() {
        throw new TypeError("Embedded S3 transport configuration is fixed");
      },
      async handle(
        request: SignedRequest,
        options?: { abortSignal?: unknown },
      ) {
        const read = request.method === "GET" || request.method === "HEAD";

        if ((read && request.body != null) || request.port !== undefined) {
          throw new TypeError("Expected a bodyless embedded S3 request");
        }

        const abort = options?.abortSignal;

        if (abort !== undefined && !(abort instanceof AbortSignal)) {
          throw new TypeError("Expected an AbortSignal");
        }

        const signal =
          abort === undefined
            ? lifetime.signal
            : AbortSignal.any([lifetime.signal, abort]);

        if (signal.aborted) {
          throw aborted();
        }

        const headers = Object.entries(request.headers).map(
          ([name, value]) => ({ name, value }),
        );

        const call = new Call({ signal }, false);

        try {
          const body =
            typeof request.body === "string"
              ? Buffer.from(request.body)
              : source(request.body ?? new Uint8Array());

          const result = await transfer(
            (upload, cancellation) =>
              client.send(
                request.method,
                target(request),
                headers,
                upload,
                cancellation,
              ),
            body,
            { signal },
          );

          const cursor = await fromNative(result.body, call);

          return {
            response: {
              statusCode: result.statusCode,
              headers: Object.fromEntries(
                result.headers.map(({ name, value }) => [name, value]),
              ),
              body: stream(cursor, signal),
            },
          };
        } catch (error: unknown) {
          call.close();

          if (signal.aborted) {
            throw aborted();
          }

          throw storageError(error);
        }
      },
    },
  });
}
