use std::io::Write;

use clap::ArgMatches;
use mikrio::{
    Delivery, DeliveryState, DeliverySummary, DiscardDeliveryInput, FlushDeliveriesInput,
    GetDeliveryInput, ListDeliveriesInput, RetryDeliveryInput, S3Store, StorageError,
};
use serde_json::{Value, json};

use super::argument;
use crate::presentation::{page_json, timestamp};
use crate::{Arguments, Failure, Phase, Reporter, Shutdown};

pub(super) async fn run(
    store: &S3Store,
    shutdown: &mut Shutdown,
    reporter: &mut Reporter<impl Write, impl Write>,
) -> Result<(), Failure> {
    let worker = store.start_delivery().await?;

    if reporter.delivery_ready().is_err() {
        worker.close().await?;
        return Err(Failure::io(Phase::Output, "cannot write worker readiness"));
    }

    tokio::select! {
        () = shutdown.wait() => worker.close().await?,
        result = worker.wait() => result?,
    }

    Ok(())
}

pub(super) async fn execute(store: &S3Store, arguments: &Arguments) -> Result<Value, Failure> {
    let values = &arguments.values;
    let id = || argument(values, "delivery-id");
    let invalid = |error: StorageError| Failure::storage(Phase::Arguments, &error, false);

    match arguments.command {
        "delivery get" => {
            let input = GetDeliveryInput::builder(id()?).build().map_err(invalid)?;
            receipt(&store.get_delivery(input).await?)
        }
        "delivery retry" => {
            let input = RetryDeliveryInput::builder(id()?)
                .build()
                .map_err(invalid)?;

            receipt(&store.retry_delivery(input).await?)
        }
        "delivery discard" => {
            let input = DiscardDeliveryInput::builder(id()?, argument(values, "sha256")?)
                .build()
                .map_err(invalid)?;

            receipt(&store.discard_delivery(input).await?)
        }
        "delivery list" => {
            let mut input = ListDeliveriesInput::builder();

            if let Some(key) = values.get_one::<String>("key") {
                input = input.key(key);
            }

            if let Some(state) = values.get_one::<String>("state") {
                let state = match state.as_str() {
                    "pending" => DeliveryState::Pending,
                    "uploading" => DeliveryState::Uploading,
                    "retry-scheduled" => DeliveryState::RetryScheduled,
                    "uncertain" => DeliveryState::Uncertain,
                    "blocked" => DeliveryState::Blocked,
                    "conflict" => DeliveryState::Conflict,
                    "confirmed" => DeliveryState::Confirmed,
                    "discarded" => DeliveryState::Discarded,
                    _ => return Err(Failure::argument("invalid delivery state")),
                };

                input = input.state(state);
            }

            if let Some(limit) = values.get_one::<String>("max-results") {
                input = input.max_results(
                    limit
                        .parse()
                        .map_err(|_| Failure::argument("invalid page size"))?,
                );
            }

            if let Some(token) = values.get_one::<String>("continuation-token") {
                input = input.continuation_token(token);
            }

            let page = store
                .list_deliveries(input.build().map_err(invalid)?)
                .await?;

            let items = page.items().iter().map(receipt).collect::<Result<_, _>>()?;
            Ok(page_json("items", items, page.next_continuation_token()))
        }
        _ => Err(Failure::argument("unknown delivery operation")),
    }
}

pub(super) async fn flush(
    store: &S3Store,
    values: &ArgMatches,
) -> Result<DeliverySummary, Failure> {
    let timeout = values
        .get_one::<u64>("timeout-ms")
        .copied()
        .ok_or_else(|| Failure::argument("missing timeout"))?;

    let input = FlushDeliveriesInput::builder(timeout)
        .build()
        .map_err(|error| Failure::storage(Phase::Arguments, &error, false))?;

    Ok(store.flush_deliveries(input).await?)
}

pub(super) fn summary_json(summary: &DeliverySummary) -> Value {
    json!({
        "complete": summary.complete(),
        "total": summary.total(),
        "confirmed": summary.confirmed(),
        "pending": summary.pending(),
        "uncertain": summary.uncertain(),
        "blocked": summary.blocked(),
        "conflicts": summary.conflicts(),
        "discarded": summary.discarded(),
        "timedOut": summary.timed_out(),
    })
}

fn receipt(value: &Delivery) -> Result<Value, Failure> {
    let invalid = |_| Failure::io(Phase::Output, "cannot format delivery timestamp");

    let mut output = json!({
        "deliveryId": value.delivery_id(),
        "bucket": value.bucket(),
        "key": value.key(),
        "state": value.state().as_str(),
        "contentLength": value.content_length(),
        "sha256": value.sha256(),
        "attempts": value.attempts(),
        "acceptedAt": timestamp(value.accepted_at()).map_err(invalid)?,
        "updatedAt": timestamp(value.updated_at()).map_err(invalid)?,
        "localAvailable": value.local_available(),
        "cleanupPending": value.cleanup_pending(),
        "orphanRisk": value.orphan_risk(),
    });

    for (name, field) in [
        ("nextAttemptAt", value.next_attempt_at()),
        ("confirmedAt", value.confirmed_at()),
    ] {
        if let Some(time) = field {
            output[name] = timestamp(time).map_err(invalid)?.into();
        }
    }

    for (name, field) in [
        ("lastErrorCode", value.last_error_code()),
        ("etag", value.etag()),
        ("versionId", value.version_id()),
    ] {
        if let Some(text) = field {
            output[name] = text.into();
        }
    }

    Ok(output)
}
