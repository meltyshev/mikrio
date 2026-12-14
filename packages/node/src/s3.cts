import { markAsUncloneable } from "node:worker_threads";
import {
  fromNative as bodyFromNative,
  getObject,
  type ObjectBody,
} from "./body.cjs";
import { Call, invoke, openStore } from "./calls.cjs";
import { StorageError, beforeMutation, storageError } from "./errors.cjs";
import type { CallOptions, StoreInfo } from "./index.cjs";
import {
  bucketInput,
  enqueueInput,
  optionalCount,
  deleteInput,
  putInput,
  listObjectsInput,
  listObjectsOutput,
  optionalString,
  readInput,
  readOutput,
  record,
  string,
} from "./inputs.cjs";
import {
  loadNative,
  type NativeDelivery,
  type NativeDeliveryWorker,
  type NativeS3Store,
} from "./native.cjs";
import { put, byteLength, transfer } from "./upload.cjs";
import { listen, type ListenOptions, type Server } from "./listener.cjs";
import * as multipart from "./multipart.cjs";
import type * as Multipart from "./multipart-values.cjs";
import { clientConfig } from "./s3-client.cjs";
import type {
  DeleteObjectInput,
  PutObjectInput,
  PutObjectOutput,
  HeadBucketInput,
  HeadBucketOutput,
  ListObjectsV2Input,
  ListObjectsV2Output,
  GetObjectInput,
  HeadObjectInput,
  HeadObjectOutput,
} from "./values.cjs";

export type WriteMode = "WriteThrough" | "WriteBack";
export type Freshness = "Strict" | "Ttl" | "Immutable";

export interface S3OpenOptions {
  directory: string;
  region: string;
  bucket: string;
  expectedBucketOwner: string;
  capacityBytes?: bigint | undefined;
  minFreeBytes?: bigint | undefined;
  profile?: string | undefined;
  createIfMissing?: boolean | undefined;
  freshness?: Freshness | undefined;
  writeMode?: WriteMode | undefined;
  offline?: boolean | undefined;
  ttlSeconds?: number | undefined;
}

export interface S3StoreInfo extends StoreInfo {
  readonly bucket: string;
  readonly expectedBucketOwner: string;
  readonly capacityBytes: bigint;
  readonly minFreeBytes: bigint;
  readonly freshness: Freshness;
  readonly writeMode: WriteMode;
  readonly offline: boolean;
  readonly ttlSeconds?: number | undefined;
}

export interface CacheRemoval {
  readonly entriesRemoved: bigint;
  readonly bytesRetired: bigint;
  readonly entriesSkipped: bigint;
}

export type PinObjectInput = Multipart.ObjectRef;
export type UnpinObjectInput = Multipart.ObjectRef;
export type EvictObjectInput = Multipart.ObjectRef;

export interface S3DeleteObjectOutput {
  readonly versionId?: string | undefined;
  readonly deleteMarker?: boolean | undefined;
}

export interface CacheStats {
  readonly capacityBytes: bigint;
  readonly residentBytes: bigint;
  readonly evictableBytes: bigint;
  readonly pinnedBytes: bigint;
  readonly deliveryBytes: bigint;
  readonly reservedBytes: bigint;
  readonly retiredBytes: bigint;
  readonly localReadBytes: bigint;
  readonly remoteReadBytes: bigint;
  readonly remoteRequests: bigint;
  readonly validationRequests: bigint;
  readonly evictions: bigint;
  readonly bypasses: bigint;
}

export interface S3HeadObjectOutput extends Omit<HeadObjectOutput, "tagCount"> {
  readonly tagCount?: number | undefined;
  readonly versionId?: string | undefined;
}

export interface S3GetObjectOutput extends S3HeadObjectOutput {
  readonly body: ObjectBody;
}

export type DeliveryState =
  | "Pending"
  | "Uploading"
  | "RetryScheduled"
  | "Uncertain"
  | "Blocked"
  | "Conflict"
  | "Confirmed"
  | "Discarded";

export interface Delivery {
  readonly deliveryId: string;
  readonly bucket: string;
  readonly key: string;
  readonly state: DeliveryState;
  readonly contentLength: bigint;
  readonly sha256: string;
  readonly attempts: number;
  readonly acceptedAt: Date;
  readonly updatedAt: Date;
  readonly localAvailable: boolean;
  readonly nextAttemptAt?: Date | undefined;
  readonly lastErrorCode?: string | undefined;
  readonly confirmedAt?: Date | undefined;
  readonly etag?: string | undefined;
  readonly versionId?: string | undefined;
  readonly cleanupPending: boolean;
  readonly orphanRisk: boolean;
}

export interface DeliverySummary {
  readonly complete: boolean;
  readonly total: bigint;
  readonly confirmed: bigint;
  readonly pending: bigint;
  readonly uncertain: bigint;
  readonly blocked: bigint;
  readonly conflicts: bigint;
  readonly discarded: bigint;
  readonly timedOut: boolean;
}

export interface ListDeliveriesOutput {
  readonly items: readonly Delivery[];
  readonly nextContinuationToken?: string | undefined;
}

export interface EnqueueObjectInput extends Omit<
  PutObjectInput,
  "tags" | "ifMatch" | "ifNoneMatch" | "contentLength"
> {
  deliveryId: string;
  contentLength: bigint;
}

export interface GetDeliveryInput {
  deliveryId: string;
}

export type GetDeliveryBodyInput = GetDeliveryInput;
export type RetryDeliveryInput = GetDeliveryInput;

export interface DiscardDeliveryInput extends GetDeliveryInput {
  sha256: string;
}

export interface FlushDeliveriesInput {
  timeoutMs: number;
}

export interface ListDeliveriesInput {
  key?: string | undefined;
  state?: DeliveryState | undefined;
  maxResults?: number | undefined;
  continuationToken?: string | undefined;
}

const WORKER_KEY = Symbol("DeliveryWorker constructor");
let workerFromNative: (worker: NativeDeliveryWorker) => DeliveryWorker;

/** One exclusive directory worker. Close joins settlement without flushing. */
export class DeliveryWorker {
  readonly #native: NativeDeliveryWorker;

  static {
    workerFromNative = (worker) => new DeliveryWorker(worker, WORKER_KEY);
  }

  private constructor(worker: NativeDeliveryWorker, key: typeof WORKER_KEY) {
    if (key !== WORKER_KEY) {
      throw new TypeError("Use S3Store.startDelivery to acquire a worker");
    }

    this.#native = worker;
    markAsUncloneable(this);
  }

  async close(): Promise<void> {
    try {
      await this.#native.close();
    } catch (error: unknown) {
      throw storageError(error);
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}

function receipt(value: NativeDelivery): Delivery {
  return Object.freeze({
    ...value,
    acceptedAt: new Date(value.acceptedAt),
    updatedAt: new Date(value.updatedAt),
    nextAttemptAt:
      value.nextAttemptAt === undefined
        ? undefined
        : new Date(value.nextAttemptAt),
    confirmedAt:
      value.confirmedAt === undefined ? undefined : new Date(value.confirmedAt),
  });
}

function deliveryId(value: unknown): GetDeliveryInput {
  const input = record(value, ["deliveryId"], "delivery input");
  return { deliveryId: string(input.deliveryId) };
}

const CONSTRUCTOR_KEY = Symbol("S3Store constructor");
export let fromNative: (store: NativeS3Store) => S3Store;

/** One regional bucket and its persistent directory. Writes default to write-through. */
export class S3Store {
  readonly #native: NativeS3Store;
  readonly #info: S3StoreInfo;
  #closing: Promise<void> | undefined;
  #closed = false;

  static {
    fromNative = (store) => new S3Store(store, CONSTRUCTOR_KEY);
  }

  private constructor(native: NativeS3Store, key: typeof CONSTRUCTOR_KEY) {
    if (key !== CONSTRUCTOR_KEY) {
      throw new TypeError("Use S3Store.open to acquire an S3Store");
    }

    this.#native = native;
    this.#info = Object.freeze(native.info);
    markAsUncloneable(this);
  }

  /** Open the cache bound to the specified bucket, owner and region. */
  static async open(
    options: S3OpenOptions,
    callOptions?: CallOptions,
  ): Promise<S3Store> {
    const input = openOptions(options);

    return await openStore(
      callOptions,
      (cancellation) => loadNative().openS3(input, cancellation),
      fromNative,
    );
  }

  get info(): S3StoreInfo {
    return this.#info;
  }

  /** Construct one SDK client with these options. Destroy it before close. */
  clientConfig(): ReturnType<typeof clientConfig> {
    if (this.#closed) {
      throw new StorageError("StoreClosed", "S3 connection is closed");
    }

    return clientConfig(this.#native.client(), this.#info.region);
  }

  /** Read the current cache usage and transfer counters. */
  async getCacheStats(options?: CallOptions): Promise<CacheStats> {
    const stats = await invoke(options, false, (cancellation) =>
      this.#native.getCacheStats(cancellation),
    );

    return Object.freeze(stats);
  }

  /** Read one page of the selected view. Offline pages contain only local keys. */
  async listObjectsV2(
    input: ListObjectsV2Input,
    options?: CallOptions,
  ): Promise<ListObjectsV2Output> {
    const request = listObjectsInput(input);

    const output = await invoke(options, false, (cancellation) =>
      this.#native.listObjectsV2(request, cancellation),
    );

    return listObjectsOutput(output);
  }

  /** Check access to the bound bucket. */
  async headBucket(
    input: HeadBucketInput,
    options?: CallOptions,
  ): Promise<HeadBucketOutput> {
    const fields = bucketInput(input);

    const bucketRegion = await invoke(options, false, (cancellation) =>
      this.#native.headBucket(fields, cancellation),
    );

    return Object.freeze({ bucketRegion });
  }

  /** Close unused bodies. The signal stays active until EOF or close. */
  async getObject(
    input: GetObjectInput,
    options?: CallOptions,
  ): Promise<S3GetObjectOutput> {
    return await getObject(this.#native, input, options);
  }

  /** Read metadata and evaluate conditions against the selected object. */
  async headObject(
    input: HeadObjectInput,
    options?: CallOptions,
  ): Promise<S3HeadObjectOutput> {
    const fields = readInput(input);

    const output = await invoke(options, false, (cancellation) =>
      this.#native.headObject(fields, cancellation),
    );

    return readOutput(output);
  }

  /** Bind one ready listener on this connection's engine. */
  async listen(
    options?: ListenOptions,
    callOptions?: CallOptions,
  ): Promise<Server> {
    return await listen(this.#native, options, callOptions);
  }

  /** Commit immutable bytes locally. Only an explicit worker uploads them. */
  async enqueueObject(
    input: EnqueueObjectInput,
    options?: CallOptions,
  ): Promise<Delivery> {
    let fields: ReturnType<typeof enqueueInput>;

    try {
      fields = enqueueInput(input);
    } catch (error: unknown) {
      throw beforeMutation(error);
    }

    const value = await transfer(
      (upload, cancellation) =>
        this.#native.enqueueObject(
          { deliveryId: fields.deliveryId },
          fields.input,
          upload,
          cancellation,
        ),
      fields.body,
      options,
    );

    return receipt(value);
  }

  async getDelivery(
    input: GetDeliveryInput,
    options?: CallOptions,
  ): Promise<Delivery> {
    const id = deliveryId(input);

    const value = await invoke(options, false, (cancellation) =>
      this.#native.getDelivery(id, cancellation),
    );

    return receipt(value);
  }

  async getDeliveryBody(
    input: GetDeliveryBodyInput,
    options?: CallOptions,
  ): Promise<ObjectBody> {
    const id = deliveryId(input);
    const call = new Call(options, false);

    try {
      const body = await this.#native.getDeliveryBody(id, call.cancellation);
      return await bodyFromNative(body, call);
    } catch (error: unknown) {
      call.close();
      throw storageError(error);
    }
  }

  async listDeliveries(
    input: ListDeliveriesInput = {},
    options?: CallOptions,
  ): Promise<ListDeliveriesOutput> {
    const values = record(
      input,
      ["key", "state", "maxResults", "continuationToken"],
      "ListDeliveriesInput",
    );

    const fields = {
      key: optionalString(values.key),
      state: optionalString(values.state),
      maxResults: optionalCount(values.maxResults),
      continuationToken: optionalString(values.continuationToken),
    };

    const page = await invoke(options, false, (cancellation) =>
      this.#native.listDeliveries(fields, cancellation),
    );

    return Object.freeze({
      items: Object.freeze(page.items.map(receipt)),
      nextContinuationToken: page.nextContinuationToken,
    });
  }

  async retryDelivery(
    input: RetryDeliveryInput,
    options?: CallOptions,
  ): Promise<Delivery> {
    const id = deliveryId(input);

    const value = await invoke(options, true, (cancellation) =>
      this.#native.retryDelivery(id, cancellation),
    );

    return receipt(value);
  }

  /** Abandon local custody. This can destroy the last copy. */
  async discardDelivery(
    input: DiscardDeliveryInput,
    options?: CallOptions,
  ): Promise<Delivery> {
    const values = record(
      input,
      ["deliveryId", "sha256"],
      "DiscardDeliveryInput",
    );

    const fields = {
      deliveryId: string(values.deliveryId),
      sha256: string(values.sha256),
    };

    const value = await invoke(options, true, (cancellation) =>
      this.#native.discardDelivery(fields, cancellation),
    );

    return receipt(value);
  }

  async startDelivery(options?: CallOptions): Promise<DeliveryWorker> {
    return await openStore(
      options,
      (cancellation) => this.#native.startDelivery(cancellation),
      workerFromNative,
    );
  }

  async flushDeliveries(
    input: FlushDeliveriesInput,
    options?: CallOptions,
  ): Promise<DeliverySummary> {
    const fields = record(input, ["timeoutMs"], "FlushDeliveriesInput");
    const timeout = fields.timeoutMs;

    if (typeof timeout !== "number") {
      throw new TypeError("timeoutMs must be a number");
    }

    const summary = await invoke(options, false, (cancellation) =>
      this.#native.flushDeliveries(timeout, cancellation),
    );

    return Object.freeze(summary);
  }

  /** Stream verified bytes. Write-back success acknowledges local custody. */
  async putObject(
    input: PutObjectInput,
    options?: CallOptions,
  ): Promise<PutObjectOutput> {
    let fields: ReturnType<typeof putInput>;

    try {
      fields = putInput(input);
      fields.input.contentLength ??= byteLength(fields.body);
    } catch (error: unknown) {
      throw beforeMutation(error);
    }

    return await put(this.#native, fields.input, fields.body, options);
  }

  /** Delete the current object in online write-through mode. */
  async deleteObject(
    input: DeleteObjectInput,
    options?: CallOptions,
  ): Promise<S3DeleteObjectOutput> {
    const fields = deleteInput(input);

    const result = await invoke(options, true, (cancellation) =>
      this.#native.deleteObject(fields, cancellation),
    );

    return Object.freeze(result);
  }

  /** Create a durable upload that survives connection close until completion or abort. */
  async createMultipartUpload(
    input: Multipart.CreateMultipartUploadInput,
    options?: CallOptions,
  ): Promise<Multipart.CreateMultipartUploadOutput> {
    return await multipart.createMultipartUpload(this.#native, input, options);
  }

  /** Stream one part with backpressure and preserve producer errors. */
  async uploadPart(
    input: Multipart.UploadPartInput,
    options?: CallOptions,
  ): Promise<Multipart.UploadPartOutput> {
    return await multipart.uploadPart(this.#native, input, options);
  }

  /** Publish the selected parts under the directory's write mode. */
  async completeMultipartUpload(
    input: Multipart.CompleteMultipartUploadInput,
    options?: CallOptions,
  ): Promise<Multipart.CompleteMultipartUploadOutput> {
    return await multipart.completeMultipartUpload(
      this.#native,
      input,
      options,
    );
  }

  /** Retire an incomplete upload and schedule its parts for cleanup. */
  async abortMultipartUpload(
    input: Multipart.AbortMultipartUploadInput,
    options?: CallOptions,
  ): Promise<Multipart.AbortMultipartUploadOutput> {
    return await multipart.abortMultipartUpload(this.#native, input, options);
  }

  /** Read a bounded page of detached part facts for an incomplete upload. */
  async listParts(
    input: Multipart.ListPartsInput,
    options?: CallOptions,
  ): Promise<Multipart.ListPartsOutput> {
    return await multipart.listParts(this.#native, input, options);
  }

  /** Read a bounded page of incomplete uploads and literal common prefixes. */
  async listMultipartUploads(
    input: Multipart.ListMultipartUploadsInput,
    options?: CallOptions,
  ): Promise<Multipart.ListMultipartUploadsOutput> {
    return await multipart.listMultipartUploads(this.#native, input, options);
  }

  async pinObject(input: PinObjectInput, options?: CallOptions): Promise<void> {
    const key = cacheKey(input);

    await invoke(options, true, (cancellation) =>
      this.#native.pinObject(key, cancellation),
    );
  }

  async unpinObject(
    input: UnpinObjectInput,
    options?: CallOptions,
  ): Promise<void> {
    const key = cacheKey(input);

    await invoke(options, true, (cancellation) =>
      this.#native.unpinObject(key, cancellation),
    );
  }

  async evictObject(
    input: EvictObjectInput,
    options?: CallOptions,
  ): Promise<CacheRemoval> {
    const key = cacheKey(input);

    const result = await invoke(options, true, (cancellation) =>
      this.#native.evictObject(key, cancellation),
    );

    return Object.freeze(result);
  }

  async clearCache(options?: CallOptions): Promise<CacheRemoval> {
    const result = await invoke(options, true, (cancellation) =>
      this.#native.clearCache(cancellation),
    );

    return Object.freeze(result);
  }

  /** Close the connection and release its outstanding bodies. */
  async close(): Promise<void> {
    this.#closed = true;
    let attempt: Promise<void> | undefined;

    try {
      attempt = this.#closing ?? this.#native.close();
      this.#closing = attempt;
      await attempt;
    } catch (error: unknown) {
      throw storageError(error);
    } finally {
      if (this.#closing === attempt) {
        this.#closing = undefined;
      }
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}

function openOptions(value: unknown): S3OpenOptions {
  const input = record(
    value,
    [
      "directory",
      "bucket",
      "region",
      "expectedBucketOwner",
      "capacityBytes",
      "minFreeBytes",
      "profile",
      "createIfMissing",
      "freshness",
      "writeMode",
      "offline",
      "ttlSeconds",
    ],
    "S3OpenOptions",
  );

  const {
    capacityBytes,
    minFreeBytes,
    createIfMissing,
    freshness,
    writeMode,
    offline,
    ttlSeconds,
  } = input;

  const validMode =
    writeMode === undefined ||
    writeMode === "WriteThrough" ||
    writeMode === "WriteBack";

  if (!validMode) {
    throw new StorageError("InvalidArgument", "unsupported write mode");
  }

  if (offline !== undefined && typeof offline !== "boolean") {
    throw new TypeError("offline must be a boolean or undefined");
  }

  const validFreshness =
    freshness === undefined ||
    freshness === "Strict" ||
    freshness === "Ttl" ||
    freshness === "Immutable";

  if (!validFreshness) {
    throw new StorageError("InvalidArgument", "unsupported freshness");
  }

  if (ttlSeconds !== undefined && typeof ttlSeconds !== "number") {
    throw new TypeError("ttlSeconds must be a number or undefined");
  }

  if (capacityBytes !== undefined && typeof capacityBytes !== "bigint") {
    throw new TypeError("capacityBytes must be a bigint or undefined");
  }

  if (minFreeBytes !== undefined && typeof minFreeBytes !== "bigint") {
    throw new TypeError("minFreeBytes must be a bigint or undefined");
  }

  if (createIfMissing !== undefined && typeof createIfMissing !== "boolean") {
    throw new TypeError("createIfMissing must be a boolean or undefined");
  }

  return {
    directory: string(input.directory),
    bucket: string(input.bucket),
    region: string(input.region),
    expectedBucketOwner: string(input.expectedBucketOwner),
    profile: optionalString(input.profile),
    capacityBytes,
    minFreeBytes,
    createIfMissing,
    freshness,
    writeMode,
    offline,
    ttlSeconds,
  };
}

function cacheKey(value: unknown): Multipart.ObjectRef {
  const input = record(value, ["bucket", "key"], "ObjectRef");
  return { bucket: string(input.bucket), key: string(input.key) };
}
