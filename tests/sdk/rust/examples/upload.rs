use aws_sdk_s3::{
    Client,
    config::{BehaviorVersion, Credentials, Region, retry::RetryConfig},
    error::ProvideErrorMetadata,
    primitives::ByteStream,
};
use aws_smithy_http_client::Builder;
use mikrio::testing::{Action, Failure, Rule, S3Test};

type Error = Box<dyn std::error::Error + Send + Sync>;

async fn upload(fixture: &S3Test) -> Result<(), Error> {
    let settings = fixture.connection();
    let keys = settings.credentials();

    let config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .endpoint_url(settings.endpoint())
        .region(Region::new(settings.region().to_owned()))
        .credentials_provider(Credentials::new(
            keys.access_key_id(),
            keys.secret_access_key(),
            None,
            None,
            "fixture",
        ))
        .force_path_style(settings.path_style())
        .retry_config(RetryConfig::standard().with_max_attempts(1))
        .http_client(Builder::new().build_http())
        .build();

    let client = Client::from_conf(config);
    let action = Action::Fail(Failure::SlowDown);
    let rule = Rule::builder("transient", "PutObject", "photos", action);
    fixture.arm(rule.build()?)?;

    let put = || {
        client
            .put_object()
            .bucket("photos")
            .key("cover.jpg")
            .body(ByteStream::from_static(b"photo"))
            .send()
    };

    let error = put().await.err().ok_or("expected a rejection")?;
    let code = error.as_service_error().and_then(|error| error.code());

    if code != Some("SlowDown") {
        return Err("unexpected upload error".into());
    }

    put().await?;

    let saved = client
        .get_object()
        .bucket("photos")
        .key("cover.jpg")
        .send()
        .await?;

    if saved.body.collect().await?.into_bytes() != b"photo"[..] {
        return Err("wrong bytes".into());
    }

    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let fixture = S3Test::builder().bucket("photos").start().await?;
    let result = upload(&fixture).await;
    fixture.close().await?;
    result
}
