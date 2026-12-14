import { addAbortListener } from "node:events";
import { canceled, storageError, StorageError } from "./errors.cjs";
import { record } from "./inputs.cjs";
import { loadNative, type NativeCancellation } from "./native.cjs";
import type { CallOptions } from "./index.cjs";

function callSignal(value: unknown): AbortSignal | undefined {
  if (value === undefined) {
    return undefined;
  }

  const input = record(value, ["signal"], "CallOptions");

  if (input.signal !== undefined && !(input.signal instanceof AbortSignal)) {
    throw new TypeError("signal must be an AbortSignal or undefined");
  }

  return input.signal;
}

/** One owned signal registration. GET transfers it to its returned body. */
export class Call {
  readonly cancellation: NativeCancellation;
  readonly signal: AbortSignal | undefined;
  readonly #abortListener: Disposable | undefined;
  #onCancel: (() => void) | undefined;

  readonly #abort = (): void => {
    this.cancellation.cancel();
    this.#onCancel?.();
  };

  constructor(options: CallOptions | undefined, mutation: boolean) {
    this.signal = callSignal(options);

    if (this.signal?.aborted) {
      throw canceled(this.signal, mutation ? "NotCommitted" : undefined);
    }

    this.cancellation = new (loadNative().NativeCancellation)();

    if (this.signal !== undefined) {
      this.#abortListener = addAbortListener(this.signal, this.#abort);
    }

    if (this.signal?.aborted) {
      this.#abort();
    }
  }

  onCancel(callback: () => void): void {
    this.#onCancel = callback;

    if (this.signal?.aborted) {
      callback();
    }
  }

  close(): void {
    this.#abortListener?.[Symbol.dispose]();
    this.#onCancel = undefined;
  }
}

export async function invoke<T>(
  options: CallOptions | undefined,
  mutation: boolean,
  run: (cancellation: NativeCancellation) => Promise<T>,
): Promise<T> {
  const call = new Call(options, mutation);

  try {
    return await run(call.cancellation);
  } catch (error: unknown) {
    const converted = storageError(error);

    if (converted instanceof StorageError) {
      const outcome =
        converted.mutationOutcome ?? (mutation ? "Unknown" : undefined);

      if (converted.code === "OperationCanceled" && call.signal?.aborted) {
        throw canceled(call.signal, outcome, converted.partialResult);
      }

      if (outcome !== converted.mutationOutcome) {
        throw new StorageError(
          converted.code,
          converted.message,
          { cause: converted.cause },
          outcome,
          converted.partialResult,
        );
      }
    }

    throw converted;
  } finally {
    call.close();
  }
}

/** A canceled open still owns the acquired connection until cleanup finishes. */
export async function openStore<
  Native extends { close(): Promise<void> },
  Store,
>(
  callOptions: CallOptions | undefined,
  open: (cancellation: NativeCancellation) => Promise<Native>,
  construct: (native: Native) => Store,
): Promise<Store> {
  const call = new Call(callOptions, false);
  const { signal, cancellation } = call;

  try {
    // Recheck after registration so a signal cannot be missed during setup.
    if (signal?.aborted) {
      throw canceled(signal);
    }

    const store = await open(cancellation);

    if (signal?.aborted) {
      const error = canceled(signal);

      try {
        await store.close();
      } catch (closeError: unknown) {
        throw new AggregateError(
          [error, storageError(closeError)],
          "Open cancellation cleanup failed",
          { cause: closeError },
        );
      }

      throw error;
    }

    return construct(store);
  } catch (error: unknown) {
    const translated = storageError(error);

    const wasCanceled =
      translated instanceof StorageError &&
      translated.code === "OperationCanceled";

    if (wasCanceled && signal?.aborted) {
      throw canceled(signal);
    }

    throw translated;
  } finally {
    call.close();
  }
}
