import { inspect } from "node:util";
import { isProxy } from "node:util/types";
import { markAsUncloneable } from "node:worker_threads";
import type { Credentials } from "./listener.cjs";
import { loadNative, type NativeS3Test } from "./native.cjs";
import type { MutationOutcome } from "./values.cjs";

/** A parsed scenario rule. Every supplied field must be a JSON value. */
export interface Rule {
  readonly id: string;
  readonly match: {
    readonly operation:
      | "PutObject"
      | "GetObject"
      | "HeadObject"
      | "DeleteObject"
      | "CreateMultipartUpload"
      | "UploadPart"
      | "CompleteMultipartUpload"
      | "AbortMultipartUpload";
    readonly bucket: string;
    readonly key?: string;
    readonly prefix?: string;
    readonly partNumber?: number;
  };
  readonly action:
    | { readonly type: "fail"; readonly code: "SlowDown" | "InternalError" }
    | { readonly type: "delay"; readonly ms: number }
    | { readonly type: "loseResponse" };
  readonly times?: number;
}

/** A complete scenario document using the same JSON fields as the CLI. */
export interface Scenario {
  readonly schemaVersion: 1;
  readonly buckets?: readonly string[];
  readonly rules?: readonly Rule[];
}

export type S3TestOptions =
  | { scenario: Scenario; buckets?: undefined; rules?: undefined }
  | {
      scenario?: undefined;
      buckets?: readonly string[] | undefined;
      rules?: readonly Rule[] | undefined;
    };

export interface S3Connection {
  readonly endpoint: string;
  readonly region: string;
  readonly credentials: Credentials;
  readonly pathStyle: true;
}

export interface ClientConfig {
  endpoint: string;
  region: string;
  credentials: { accessKeyId: string; secretAccessKey: string };
  forcePathStyle: true;
}

export interface EventFilter {
  operation?: string | undefined;
  bucket?: string | undefined;
  key?: string | undefined;
  ruleId?: string | undefined;
  after?: number | undefined;
  limit?: number | undefined;
}

export interface Event {
  readonly seq: number;
  readonly attempt: number;
  readonly requestId?: string;
  readonly operation: string;
  readonly partNumber?: number;
  readonly status?: number;
  readonly errorCode?: string;
  readonly outcome?: MutationOutcome;
  readonly delivery: "response" | "suppressed" | "aborted";
  readonly ruleId?: string;
  readonly effect?: "applied" | "missed";
  readonly durationMs: number;
  readonly delayMs?: number;
}

export interface EventPage {
  readonly items: readonly Event[];
  readonly next: number;
  readonly through: number;
  readonly dropped: number;
  readonly inFlight: number;
}

export interface RuleCounts {
  readonly id: string;
  readonly times: number;
  readonly claimed: number;
  readonly applied: number;
  readonly missed: number;
}

export interface Verification {
  readonly rules: readonly RuleCounts[];
  readonly closed: boolean;
}

export interface S3TestCleanup {
  close(): Promise<Verification>;
}

export type S3TestErrorCode =
  | "InvalidScenario"
  | "DuplicateRule"
  | "InvalidRequest"
  | "InvalidState"
  | "TraceGap"
  | "Busy"
  | "ObservationFailed"
  | "UnmetRules"
  | "OpenFailed"
  | "CleanupFailed";

interface Failure {
  code: S3TestErrorCode;
  closed: boolean;
  oldest?: number;
  inFlight?: number;
  rules?: readonly RuleCounts[];
  openError?: S3TestErrorCode;
  verificationError?: S3TestErrorCode;
  cleanup?: S3TestCleanup;
}

/** Fixture failures are separate from storage and SDK service errors. */
export class S3TestError extends Error {
  readonly code: S3TestErrorCode;
  readonly closed: boolean;
  readonly oldest?: number | undefined;
  readonly inFlight?: number | undefined;
  readonly rules?: readonly RuleCounts[] | undefined;
  readonly openError?: S3TestErrorCode | undefined;
  readonly verificationError?: S3TestErrorCode | undefined;
  readonly cleanup?: S3TestCleanup | undefined;

  constructor(detail: Failure) {
    super(detail.code);
    this.name = "S3TestError";
    this.code = detail.code;
    this.closed = detail.closed;
    this.oldest = detail.oldest;
    this.inFlight = detail.inFlight;
    this.rules = detail.rules && freezeRecords(detail.rules);
    this.openError = detail.openError;
    this.verificationError = detail.verificationError;
    this.cleanup = detail.cleanup;
  }

  [inspect.custom](): string {
    return `S3TestError: ${this.code}`;
  }
}

function freezeRecords<T extends object>(
  records: readonly T[],
): readonly Readonly<T>[] {
  return Object.freeze(records.map((record) => Object.freeze(record)));
}

function verification(result: Verification): Verification {
  return Object.freeze({
    closed: result.closed,
    rules: freezeRecords(result.rules),
  });
}

function fixtureError(
  error: unknown,
  retry?: S3TestCleanup,
  openError?: S3TestErrorCode,
): unknown {
  if (error instanceof S3TestError) {
    return error;
  }

  if (!(error instanceof Error && "code" in error && "closed" in error)) {
    return error;
  }

  // Only the native fixture adapter supplies this error shape. Never pass its
  // rollback object or its JavaScript stack through to the caller.
  const detail = error as Error & Failure;

  if (detail.code === "CleanupFailed") {
    const cleanup = detail.cleanup
      ? new Shutdown(detail.cleanup, detail.openError)
      : retry;

    if (cleanup) {
      return new S3TestError({
        ...detail,
        ...(openError && { openError }),
        cleanup,
      });
    }
  }

  return new S3TestError(detail);
}

/** Join concurrent waiters. Only unconfirmed disposal starts another attempt. */
class Shutdown implements S3TestCleanup {
  readonly #openError: S3TestErrorCode | undefined;
  #target: S3TestCleanup | undefined;
  #closing: Promise<Verification> | undefined;

  constructor(target: S3TestCleanup, openError?: S3TestErrorCode) {
    this.#target = target;
    this.#openError = openError;
    markAsUncloneable(this);
  }

  get closed(): boolean {
    return this.#target === undefined;
  }

  close(): Promise<Verification> {
    return (this.#closing ??= Promise.resolve().then(() => this.#finish()));
  }

  async #finish(): Promise<Verification> {
    const target = this.#target;

    if (!target) {
      throw new S3TestError({ code: "InvalidState", closed: true });
    }

    try {
      const result = await target.close();
      this.#target = undefined;
      return verification(result);
    } catch (error) {
      const failure = fixtureError(error, this, this.#openError);

      if (failure instanceof S3TestError && failure.closed) {
        this.#target = undefined;
      } else {
        this.#closing = undefined;
      }

      throw failure;
    }
  }
}

// Snapshot data properties before JSON encoding. Accessors, custom toJSON,
// holes and non-JSON values must never change which fields reach Rust.
function snapshot(
  value: unknown,
  depth: number,
  optional?: readonly string[],
  budget = { remaining: 2048 },
): unknown {
  // Shared containers can expand exponentially even at a bounded depth.
  // A full scenario with 128 rules and 64 buckets has fewer than 1500 values.
  if (budget.remaining === 0) {
    throw new TypeError("too many JSON values");
  }

  budget.remaining -= 1;

  if (value === null || typeof value === "boolean") {
    return value;
  }

  if (typeof value === "string") {
    return value;
  }

  if (typeof value === "number" && Number.isSafeInteger(value)) {
    return value;
  }

  if (typeof value !== "object" || depth === 0 || isProxy(value)) {
    throw new TypeError("expected parsed JSON");
  }

  const keys = Reflect.ownKeys(value);
  const array = Array.isArray(value);
  const prototype: unknown = Object.getPrototypeOf(value);

  if (array) {
    if (keys.length !== value.length + 1) {
      throw new TypeError("expected a dense array");
    }
  } else if (prototype !== Object.prototype && prototype !== null) {
    throw new TypeError("expected a plain object");
  }

  const result = Object.create(null) as Record<string, unknown>;
  const items: unknown[] = [];

  for (const key of keys) {
    if (array && key === "length") {
      continue;
    }

    const field = Object.getOwnPropertyDescriptor(value, key);

    if (typeof key !== "string" || !field?.enumerable || !("value" in field)) {
      throw new TypeError("expected JSON data properties");
    }

    // Omission applies only to known wrapper options. Scenario documents and
    // rules must survive JSON encoding exactly as supplied.
    if (field.value === undefined && optional?.includes(key)) {
      continue;
    }

    if (array) {
      if (key !== String(items.length)) {
        throw new TypeError("unexpected array property");
      }

      items.push(snapshot(field.value, depth - 1, undefined, budget));
    } else {
      result[key] = snapshot(field.value, depth - 1, undefined, budget);
    }
  }

  return array ? items : result;
}

function encode(value: unknown, kind: "start" | "arm" | "events"): string {
  try {
    if (kind === "arm") {
      return JSON.stringify(snapshot(value, 16));
    }

    if (kind === "events") {
      return JSON.stringify(
        snapshot(value, 1, [
          "operation",
          "bucket",
          "key",
          "ruleId",
          "after",
          "limit",
        ]),
      );
    }

    const options = snapshot(value, 17, ["scenario", "buckets", "rules"]);

    if (!options || typeof options !== "object" || Array.isArray(options)) {
      throw new TypeError("expected fixture options");
    }

    const keys = Object.keys(options);

    if ("scenario" in options && keys.length === 1) {
      return JSON.stringify(options.scenario);
    }

    if (keys.some((key) => key !== "buckets" && key !== "rules")) {
      throw new TypeError("unexpected fixture option");
    }

    return JSON.stringify({ schemaVersion: 1, ...options });
  } catch {
    throw new S3TestError({
      code: kind === "events" ? "InvalidRequest" : "InvalidScenario",
      closed: kind === "start",
    });
  }
}

async function control<T>(run: () => T): Promise<T> {
  try {
    return await run();
  } catch (error) {
    throw fixtureError(error);
  }
}

function privateSettings<T extends object>(settings: T): T {
  const redacted = () => "[REDACTED]";

  return Object.defineProperties(settings, {
    [inspect.custom]: { value: redacted },
    toJSON: { value: redacted },
  });
}

let fromNative: (native: NativeS3Test) => S3Test;

/** Experimental local fixture. Await close or use withS3Test. */
export class S3Test implements S3TestCleanup {
  readonly #info: NativeS3Test["info"];
  readonly #shutdown: Shutdown;
  #native: NativeS3Test | undefined;

  static {
    fromNative = (native) => new S3Test(native);
  }

  private constructor(native: NativeS3Test) {
    this.#native = native;
    this.#info = native.info;
    this.#shutdown = new Shutdown(native);
    markAsUncloneable(this);
  }

  get #ready(): NativeS3Test {
    if (!this.#native) {
      throw new S3TestError({
        code: "InvalidState",
        closed: this.#shutdown.closed,
      });
    }

    return this.#native;
  }

  get fixtureId(): string {
    return this.#info.fixtureId;
  }

  get connection(): S3Connection {
    const { endpoint, region, accessKeyId, secretAccessKey, pathStyle } =
      this.#info;

    const credentials = Object.freeze(
      privateSettings({ accessKeyId, secretAccessKey }),
    );

    return Object.freeze(
      privateSettings({ endpoint, region, credentials, pathStyle }),
    );
  }

  /** Detached options. The application owns the SDK client and its bodies. */
  clientConfig(): ClientConfig {
    const { endpoint, region, accessKeyId, secretAccessKey } = this.#info;
    const credentials = privateSettings({ accessKeyId, secretAccessKey });

    return privateSettings({
      endpoint,
      region,
      credentials,
      forcePathStyle: true as const,
    });
  }

  /** Append one expectation before starting the matching requests. */
  arm(rule: Rule): Promise<void> {
    return control(() => this.#ready.arm(encode(rule, "arm")));
  }

  /** Read terminal attempts in sequence order. */
  events(filter: EventFilter = {}): Promise<EventPage> {
    return control(() => {
      const page = this.#ready.events(encode(filter, "events"));
      return Object.freeze({ ...page, items: freezeRecords(page.items) });
    });
  }

  /** Snapshot expectations without closing the fixture. */
  verify(): Promise<Verification> {
    return control(() => verification(this.#ready.verify()));
  }

  /** Verify and dispose. Retry only when cleanup remains unconfirmed. */
  close(): Promise<Verification> {
    this.#native = undefined;
    return this.#shutdown.close();
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}

/** Start with shorthand buckets and rules, or a complete parsed scenario. */
export async function startS3Test(
  options: S3TestOptions = {},
): Promise<S3Test> {
  const scenario = encode(options, "start");
  const addon = loadNative();

  try {
    return fromNative(await addon.startS3Test(scenario));
  } catch (error) {
    throw fixtureError(error);
  }
}

/** Always verify and dispose, preserving a callback failure alongside teardown. */
export async function withS3Test<T>(
  options: S3TestOptions,
  run: (fixture: S3Test) => T | Promise<T>,
): Promise<T> {
  const fixture = await startS3Test(options);
  let result: T;

  try {
    result = await run(fixture);
  } catch (error) {
    try {
      await fixture.close();
    } catch (cleanup) {
      throw new AggregateError(
        [error, cleanup],
        "S3 test and shutdown failed",
        { cause: cleanup },
      );
    }

    throw error;
  }

  await fixture.close();
  return result;
}
