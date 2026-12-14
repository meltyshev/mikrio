//! One bound S3 connection per foreground command.

mod delivery;

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

use clap::ArgMatches;
use mikrio::{
    CacheRemoval, EvictObjectInput, Freshness, ListenOptions, PinObjectInput, S3OpenOptions,
    S3Store, Server, StorageError, UnpinObjectInput, WriteMode,
};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::{
    Arguments, Diagnostics, Failure, Phase, Reporter, Shutdown, child, listener_failure,
    serve_ready,
};

pub(super) async fn run(
    arguments: Arguments,
    mut shutdown: Shutdown,
    reporter: &mut Reporter<impl Write, impl Write>,
    diagnostics: &mut Diagnostics,
) -> Option<i32> {
    let (store, child) = match shutdown.settle(open(&arguments)).await {
        Ok(request) => request,
        Err(error) => {
            reporter.error(&error);
            return None;
        }
    };

    let mut completed = false;
    let mut status = None;

    if shutdown.is_requested().await {
        reporter.error(&Failure::interrupted(Phase::Open));
    } else if arguments.command == "delivery run" {
        if let Err(error) = delivery::run(&store, &mut shutdown, reporter).await {
            reporter.error(&error);
        }
    } else if !arguments.command.starts_with("s3 ") {
        let result = if arguments.command == "delivery flush" {
            tokio::select! {
                () = shutdown.wait() => Err(Failure::interrupted(Phase::Operation)),
                result = delivery::flush(&store, &arguments.values) => result.map(|summary| {
                    status = (!summary.complete()).then_some(1);
                    delivery::summary_json(&summary)
                }),
            }
        } else if arguments.command.starts_with("delivery ") {
            shutdown.settle(delivery::execute(&store, &arguments)).await
        } else {
            shutdown.settle(cache(&store, &arguments)).await
        };

        match result {
            Ok(value) => {
                completed = !matches!(
                    arguments.command,
                    "cache stats" | "delivery get" | "delivery list" | "delivery flush"
                );

                if reporter.value(&value).is_err() {
                    reporter.error(
                        &Failure::io(Phase::Output, "cannot write command result")
                            .completed(completed),
                    );
                }

                if shutdown.is_requested().await {
                    reporter.error(&Failure::interrupted(Phase::Operation).completed(completed));
                }
            }
            Err(error) => reporter.error(&error),
        }
    } else {
        let mut options = ListenOptions::default();

        if arguments.command == "s3 serve"
            && let Some(port) = arguments.values.get_one::<u16>("port")
        {
            options = options.port(*port);
        }

        let info = store.info();

        let worker = info.write_mode() == WriteMode::WriteBack
            && !info.offline()
            && !arguments.values.get_flag("no-worker");

        let started = async {
            let delivery = if worker {
                Some(store.start_delivery().await?)
            } else {
                None
            };

            let server = store.listen(options).await?;
            Ok::<_, StorageError>((server, delivery))
        };

        match shutdown.settle(started).await {
            Ok((server, delivery)) => {
                if reporter.s3_mode(info, worker).is_err() {
                    reporter.error(&Failure::io(Phase::Output, "cannot write S3 mode"));
                } else if let Some(command) = child {
                    status = launch(command, &server, &mut shutdown, reporter).await;
                } else {
                    serve_ready(server, true, &mut shutdown, reporter, diagnostics).await;
                }

                if let Some(worker) = delivery
                    && let Err(error) = worker.close().await
                {
                    reporter.error(&Failure::storage(Phase::Close, &error, false));
                }
            }
            Err(error) => reporter.error(&Failure::storage(Phase::Open, &error, false)),
        }
    }

    if let Err(error) = store.close().await {
        reporter.error(&Failure::storage(Phase::Close, &error, false).completed(completed));
    }

    crate::finish_diagnostics(diagnostics, reporter, completed);
    status
}

fn argument<'a>(values: &'a ArgMatches, name: &str) -> Result<&'a str, Failure> {
    values
        .get_one::<String>(name)
        .map(String::as_str)
        .ok_or_else(|| Failure::argument(format!("missing {name}")))
}

async fn open(arguments: &Arguments) -> Result<(S3Store, Option<Command>), Failure> {
    let values = &arguments.values;
    let directory = Path::new(argument(values, "directory")?).to_owned();

    let child = (arguments.command == "s3 run")
        .then(|| child_command(values))
        .transpose()?;

    let mut options = if arguments.command.starts_with("s3 ") {
        options(&directory, values)?
    } else {
        tokio::task::spawn_blocking(move || mikrio::embedding::s3_options(&directory))
            .await
            .map_err(|_| Failure::io(Phase::Open, "cannot inspect the S3 binding"))?
            .map_err(|error| Failure::storage(Phase::Open, &error, false))?
    };

    if let Ok(Some(profile)) = values.try_get_one::<String>("profile") {
        options = options.profile(profile);
    }

    options
        .validate()
        .map_err(|error| Failure::storage(Phase::Arguments, &error, false))?;

    let store = S3Store::open(options)
        .await
        .map_err(|error| Failure::storage(Phase::Open, &error, false))?;

    Ok((store, child))
}

fn options(directory: &Path, values: &ArgMatches) -> Result<S3OpenOptions, Failure> {
    let mut options = S3OpenOptions::new(directory)
        .bucket(argument(values, "bucket")?)
        .region(argument(values, "region")?)
        .expected_bucket_owner(argument(values, "expected-bucket-owner")?);

    let offline = values.get_flag("offline");

    let write_back = values
        .get_one::<String>("write-mode")
        .is_some_and(|mode| mode == "write-back");

    if values.get_flag("no-worker") && (!write_back || offline) {
        return Err(Failure::argument("--no-worker requires online write-back"));
    }

    options = options.offline(offline);

    if write_back {
        options = options.write_mode(WriteMode::WriteBack);
    }

    if let Some(size) = values.get_one::<String>("capacity-bytes") {
        options = options.capacity_bytes(parse_byte_size(size)?);
    }

    if let Some(size) = values.get_one::<String>("min-free-bytes") {
        options = options.min_free_bytes(parse_byte_size(size)?);
    }

    if let Some(policy) = values.get_one::<String>("freshness") {
        options = options.freshness(match policy.to_ascii_lowercase().as_str() {
            "ttl" => Freshness::Ttl,
            "immutable" => Freshness::Immutable,
            _ => Freshness::Strict,
        });
    }

    if let Some(seconds) = values.get_one::<u64>("ttl-seconds") {
        options = options.ttl_seconds(*seconds);
    }

    Ok(options)
}

fn parse_byte_size(value: &str) -> Result<u64, Failure> {
    let invalid =
        || Failure::argument("expected decimal bytes or an integer with KiB, MiB, GiB or TiB");

    let digits = value.trim_end_matches(char::is_alphabetic);

    let scale = match value.strip_prefix(digits) {
        Some("") => 1,
        Some("KiB") => 1 << 10,
        Some("MiB") => 1 << 20,
        Some("GiB") => 1 << 30,
        Some("TiB") => 1 << 40,
        _ => return Err(invalid()),
    };

    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }

    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .ok_or_else(invalid)
}

fn child_command(values: &ArgMatches) -> Result<Command, Failure> {
    let mut program = values.get_many::<OsString>("program").into_iter().flatten();

    let executable = program
        .next()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Failure::argument("missing S3 program"))?;

    let mut command = Command::new(executable);

    for argument in program {
        let flag = argument
            .as_encoded_bytes()
            .split(|byte| *byte == b'=')
            .next();

        if matches!(
            flag,
            Some(
                b"--endpoint-url"
                    | b"--endpoint"
                    | b"--profile"
                    | b"--region"
                    | b"--no-sign-request"
            )
        ) {
            return Err(Failure::argument(
                "the child must use the supplied endpoint, credentials and region",
            ));
        }

        command.arg(argument);
    }

    Ok(command)
}

async fn launch(
    mut command: Command,
    server: &Server,
    shutdown: &mut Shutdown,
    reporter: &mut Reporter<impl Write, impl Write>,
) -> Option<i32> {
    let credentials = server.credentials();
    let empty = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let loopback = "127.0.0.1,localhost,::1";
    child::clear_aws(&mut command);

    command
        .kill_on_drop(true)
        .env("NO_PROXY", loopback)
        .env("no_proxy", loopback)
        .env("AWS_ENDPOINT_URL_S3", server.endpoint())
        .env("AWS_ACCESS_KEY_ID", credentials.access_key_id())
        .env("AWS_SECRET_ACCESS_KEY", credentials.secret_access_key())
        .env("AWS_REGION", server.region())
        .env("AWS_DEFAULT_REGION", server.region())
        .env("AWS_CONFIG_FILE", empty)
        .env("AWS_SHARED_CREDENTIALS_FILE", empty)
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("AWS_MAX_ATTEMPTS", "1");

    let result = if shutdown.is_requested().await {
        reporter.error(&Failure::interrupted(Phase::Open));
        None
    } else if let Ok(status) = child::run(command, shutdown, async {
        reporter.error(&listener_failure(server.closed().await));
    })
    .await
    {
        if status == 0 && shutdown.is_requested().await {
            reporter.error(&Failure::interrupted(Phase::Operation));
        }

        (status != 0).then_some(status)
    } else {
        reporter.error(&Failure::io(Phase::Operation, "cannot run the S3 child"));
        None
    };

    if let Err(error) = server.close().await {
        reporter.error(&Failure::storage(Phase::Close, &error, false));
    }

    result
}

async fn cache(store: &S3Store, arguments: &Arguments) -> Result<Value, Failure> {
    let bucket = store.info().bucket();
    let key = || argument(&arguments.values, "key");
    let invalid = |error: StorageError| Failure::storage(Phase::Arguments, &error, false);

    match arguments.command {
        "cache stats" => {
            let stats = store.get_cache_stats().await?;

            Ok(json!({
                "capacityBytes": stats.capacity_bytes(),
                "residentBytes": stats.resident_bytes(),
                "evictableBytes": stats.evictable_bytes(),
                "pinnedBytes": stats.pinned_bytes(),
                "deliveryBytes": stats.delivery_bytes(),
                "reservedBytes": stats.reserved_bytes(),
                "retiredBytes": stats.retired_bytes(),
                "localReadBytes": stats.local_read_bytes(),
                "remoteReadBytes": stats.remote_read_bytes(),
                "remoteRequests": stats.remote_requests(),
                "validationRequests": stats.validation_requests(),
                "evictions": stats.evictions(),
                "bypasses": stats.bypasses(),
            }))
        }
        "cache pin" => {
            let input = PinObjectInput::builder(bucket, key()?)
                .build()
                .map_err(invalid)?;

            store.pin_object(input).await?;
            Ok(json!({}))
        }
        "cache unpin" => {
            let input = UnpinObjectInput::builder(bucket, key()?)
                .build()
                .map_err(invalid)?;

            store.unpin_object(input).await?;
            Ok(json!({}))
        }
        "cache evict" => {
            let input = EvictObjectInput::builder(bucket, key()?)
                .build()
                .map_err(invalid)?;

            Ok(removal(&store.evict_object(input).await?))
        }
        "cache clear" => Ok(removal(&store.clear_cache().await?)),
        _ => Err(Failure::argument("unknown cache operation")),
    }
}

fn removal(result: &CacheRemoval) -> Value {
    json!({
        "entriesRemoved": result.entries_removed(),
        "bytesRetired": result.bytes_retired(),
        "entriesSkipped": result.entries_skipped(),
    })
}
