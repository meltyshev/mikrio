mod checks;
mod multipart;

use std::{error::Error, io, process::ExitCode};

use aws_sdk_s3::{
    Client,
    config::{BehaviorVersion, Credentials, Region, retry::RetryConfig},
    error::{ProvideErrorMetadata, SdkError},
    primitives::ByteStream,
};
use aws_smithy_http_client::Builder;
use aws_smithy_runtime_api::client::{
    interceptors::{Intercept, context::BeforeTransmitInterceptorContextRef},
    runtime_components::RuntimeComponents,
};
use aws_smithy_types::config_bag::ConfigBag;
use mikrio::MutationOutcome;
use mikrio::testing::{Effect, EventFilter, S3Test, Scenario};
use serde_json::{Value, json};

type Failure = Box<dyn Error + Send + Sync>;

#[derive(Debug)]
struct Origin(String);

impl Intercept for Origin {
    fn name(&self) -> &'static str {
        "FixtureOrigin"
    }

    fn read_before_transmit(
        &self,
        context: &BeforeTransmitInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), Failure> {
        if !context.request().uri().starts_with(&self.0) {
            return Err("unexpected SDK destination".into());
        }

        Ok(())
    }
}

fn retry_limit(scenario: &str) -> Option<u32> {
    match scenario {
        "default" => None,
        "automatic" | "exhausted" => Some(2),
        _ => Some(1),
    }
}

fn client(
    endpoint: &str,
    region: &str,
    access: &str,
    secret: &str,
    max_attempts: Option<u32>,
) -> Result<Client, Failure> {
    let port: u16 = endpoint
        .strip_prefix("http://127.0.0.1:")
        .ok_or("origin")?
        .parse()?;

    if port == 0
        || endpoint != format!("http://127.0.0.1:{port}")
        || region != "us-east-1"
        || access.is_empty()
        || secret.is_empty()
    {
        return Err("invalid connection settings".into());
    }

    let mut config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(region.to_owned()))
        .endpoint_url(endpoint)
        .force_path_style(true)
        .credentials_provider(Credentials::new(access, secret, None, None, "fixture"))
        .http_client(Builder::new().build_http())
        .interceptor(Origin(format!("{endpoint}/")));

    if let Some(attempts) = max_attempts {
        config = config.retry_config(RetryConfig::standard().with_max_attempts(attempts));
    }

    Ok(Client::from_conf(config.build()))
}

fn service<E: ProvideErrorMetadata>(result: &SdkError<E>, status: u16, code: &str) -> bool {
    matches!(
        result,
        SdkError::ServiceError(error)
            if error.raw().status().as_u16() == status && error.err().code() == Some(code)
    )
}

async fn missing(sdk: &Client, bucket: &str, key: &str) -> Result<(), Failure> {
    let error = sdk
        .head_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .err()
        .ok_or("object exists unexpectedly")?;

    assert!(matches!(error, SdkError::ServiceError(error) if error.raw().status().as_u16() == 404));
    Ok(())
}

fn suppressed<E>(result: &SdkError<E>) -> bool {
    let SdkError::DispatchFailure(failure) = result else {
        return false;
    };

    let mut source = failure.as_connector_error().and_then(Error::source);

    while let Some(error) = source {
        if let Some(http) = error.downcast_ref::<hyper::Error>()
            && http.is_incomplete_message()
        {
            return true;
        }

        if let Some(io) = error.downcast_ref::<io::Error>()
            && matches!(
                io.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
            )
        {
            return true;
        }

        source = error.source();
    }

    false
}

async fn object(writer: &Client, reader: &Client, loss: bool) -> Result<(), Failure> {
    let (bucket, key) = if loss {
        ("reports", "42")
    } else {
        ("photos", "cover.jpg")
    };

    let payload: &'static [u8] = if loss { b"writer-A" } else { b"retry" };

    let put = || {
        writer
            .put_object()
            .bucket(bucket)
            .key(key)
            .if_none_match("*")
            .metadata("write-id", "A")
            .body(ByteStream::from_static(payload))
            .send()
    };

    let error = put().await.err().ok_or("unexpected PUT success")?;

    if loss {
        assert!(suppressed(&error));

        assert!(service(
            &put().await.err().ok_or("unexpected retry success")?,
            412,
            "PreconditionFailed"
        ));
    } else {
        assert!(service(&error, 503, "SlowDown"));
        missing(reader, bucket, key).await?;
        put().await?;
    }

    let head = reader.head_object().bucket(bucket).key(key).send().await?;

    assert!(
        head.metadata()
            .and_then(|values| values.get("write-id"))
            .is_some_and(|id| id == "A")
    );

    let response = reader.get_object().bucket(bucket).key(key).send().await?;

    assert!(
        response
            .metadata()
            .and_then(|values| values.get("write-id"))
            .is_some_and(|id| id == "A")
    );

    assert!(response.body.collect().await?.into_bytes().as_ref() == payload);
    Ok(())
}

async fn exercise(name: &str, writer: Client, reader: Client) -> Result<(), Failure> {
    match name {
        "retry" => object(&writer, &reader, false).await,
        "lost-write" => object(&writer, &reader, true).await,
        "clean" => {
            assert!(reader.list_buckets().send().await?.buckets().is_empty());
            Ok(())
        }
        "presign" | "expiry" => {
            use aws_sdk_s3::presigning::PresigningConfig;
            use std::{collections::BTreeMap, time::Duration};

            let seconds = if name == "expiry" { 2 } else { 60 };
            let config = PresigningConfig::expires_in(Duration::from_secs(seconds))?;

            let get = reader
                .get_object()
                .bucket("photos")
                .key("signed")
                .presigned(config.clone())
                .await?;

            let read = json!({
                "url": get.uri(),
                "headers": get.headers().collect::<BTreeMap<_, _>>(),
            });

            if name == "expiry" {
                println!("{read}");
                return Ok(());
            }

            let put = writer
                .put_object()
                .bucket("photos")
                .key("signed")
                .metadata("write-id", "signed")
                .presigned(config)
                .await?;

            let write = json!({
                "url": put.uri(),
                "headers": put.headers().collect::<BTreeMap<_, _>>(),
            });

            println!("{}", json!({"get": read, "put": write}));
            Ok(())
        }
        "automatic" | "default" => {
            writer
                .put_object()
                .bucket("photos")
                .key("cover.jpg")
                .body(ByteStream::from_static(b"retry"))
                .send()
                .await?;

            let reply = reader
                .get_object()
                .bucket("photos")
                .key("cover.jpg")
                .send()
                .await?;

            assert!(reply.body.collect().await?.into_bytes().as_ref() == b"retry");
            Ok(())
        }
        "conflict" => checks::conflict(&writer, &reader).await,
        "exhausted" => checks::rejected_put(&writer, &reader, "cover.jpg").await,
        "framing" => checks::framing(&writer, &reader).await,
        "integrity" => checks::integrity(&writer).await,
        "conditions" => checks::conditions(&writer, &reader).await,
        "lost-parts" => multipart::lost_parts(&writer).await,
        "multipart" => multipart::complete(&writer).await,
        _ => Err("unknown scenario".into()),
    }
}

async fn canceled(fixture: &S3Test, sdk: Client) -> Result<(), Failure> {
    use mikrio::testing::{Action, Rule};
    use std::time::Duration;

    let request = || {
        sdk.put_object()
            .bucket("photos")
            .key("pending")
            .body(ByteStream::from_static(b"pending"))
            .send()
    };

    drop(request());
    assert!(fixture.events(&EventFilter::default())?.items().is_empty());

    fixture.arm(Rule::builder("delay", "PutObject", "photos", Action::Delay(5000)).build()?)?;
    let task = tokio::spawn(request());

    let claimed = tokio::time::timeout(Duration::from_secs(3), async {
        while !fixture
            .verify()
            .err()
            .is_some_and(|error| matches!(error.rules(), Some([rule]) if rule.claimed() == 1))
        {
            tokio::task::yield_now().await;
        }
    })
    .await;

    task.abort();
    let result = task.await;
    claimed?;
    assert!(result.is_err_and(|error| error.is_cancelled()));
    Ok(())
}

async fn run() -> Result<(), Failure> {
    let mut args = std::env::args().skip(1);
    let entry = args.next().ok_or("missing entry point")?;
    let name = args.next().ok_or("missing scenario")?;
    let max_attempts = retry_limit(&name);

    let input: Value =
        tokio::task::spawn_blocking(|| serde_json::from_reader(io::stdin().lock())).await??;

    if entry == "pipe" {
        if input["pathStyle"] != true {
            return Err("path style required".into());
        }

        let credentials = &input["credentials"];

        let sdk = || {
            client(
                input["endpoint"].as_str().ok_or("endpoint")?,
                input["region"].as_str().ok_or("region")?,
                credentials["accessKeyId"].as_str().ok_or("access")?,
                credentials["secretAccessKey"].as_str().ok_or("secret")?,
                max_attempts,
            )
        };

        return exercise(&name, sdk()?, sdk()?).await;
    }

    if entry != "embedded" {
        return Err("unknown entry point".into());
    }

    let fixture = S3Test::builder()
        .scenario(Scenario::from_value(&input)?)
        .start()
        .await?;

    let settings = fixture.connection();

    let sdk = || {
        client(
            settings.endpoint(),
            settings.region(),
            settings.credentials().access_key_id(),
            settings.credentials().secret_access_key(),
            max_attempts,
        )
    };

    let result = async {
        if !settings.path_style() {
            return Err("path style required".into());
        }

        let writer = sdk()?;

        if name == "cancel" {
            let owner = fixture.clone();
            tokio::spawn(async move { canceled(&owner, writer).await }).await??;
            return Ok(json!({}));
        }

        let reader = sdk()?;
        tokio::spawn(async move { exercise(&name, writer, reader).await }).await??;
        let page = fixture.events(&EventFilter::default())?;

        let events: Vec<_> = page
            .items()
            .iter()
            .map(|event| {
                json!({
                    "seq": event.seq(),
                    "attempt": event.attempt(),
                    "requestId": event.request_id(),
                    "operation": event.operation(),
                    "status": event.status(),
                    "errorCode": event.error_code(),
                    "partNumber": event.part_number(),
                    "ruleId": event.rule_id(),
                    "effect": event.effect().map(Effect::as_str),
                    "delivery": event.delivery().as_str(),
                    "outcome": event.outcome().map(MutationOutcome::as_str),
                    "durationMs": event.duration_ms(),
                    "delayMs": event.delay_ms(),
                })
            })
            .collect();

        let verification = fixture.verify()?;

        let rules: Vec<_> = verification
            .rules()
            .iter()
            .map(|rule| {
                json!({
                    "id": rule.id(),
                    "times": rule.times(),
                    "claimed": rule.claimed(),
                    "applied": rule.applied(),
                    "missed": rule.missed(),
                })
            })
            .collect();

        Ok::<_, Failure>(json!({
            "items": events,
            "next": page.next(),
            "through": page.through(),
            "dropped": page.dropped(),
            "inFlight": page.in_flight(),
            "rules": rules,
        }))
    }
    .await;

    let closed = fixture.close().await;

    if result.is_err() || closed.is_err() {
        eprintln!(
            "scenario failed={}, close failed={}",
            result.is_err(),
            closed.is_err()
        );

        return Err("embedded qualification failed".into());
    }

    println!("{}", result?);
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    if run().await.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_retry_budgets_override_the_sdk_default() -> Result<(), Failure> {
        for (scenario, expected) in [
            ("default", None),
            ("automatic", Some(2)),
            ("exhausted", Some(2)),
            ("retry", Some(1)),
        ] {
            let sdk = client(
                "http://127.0.0.1:42",
                "us-east-1",
                "key",
                "secret",
                retry_limit(scenario),
            )?;

            let actual = sdk.config().retry_config().map(RetryConfig::max_attempts);
            assert_eq!(actual, expected, "{scenario}");
        }

        Ok(())
    }

    #[test]
    fn rejects_invalid_origins_before_building_the_sdk() {
        for endpoint in [
            "",
            "http://127.0.0.1:0",
            "http://127.0.0.1:65536",
            "http://127.0.0.1:42/path",
            "http://127.0.0.1:42@outside.invalid",
            "https://127.0.0.1:42",
        ] {
            assert!(client(endpoint, "us-east-1", "key", "secret", Some(1)).is_err());
        }
    }

    #[test]
    fn a_local_validation_error_is_not_a_lost_response() {
        let error = SdkError::<()>::construction_failure("invalid input");
        assert!(!suppressed(&error));
    }
}
