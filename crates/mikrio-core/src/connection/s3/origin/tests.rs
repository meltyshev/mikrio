use super::{Attempt, ByteRange, Error, Headers, Origin};

#[test]
fn upload_deadlines_scale_with_the_stream_length() {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::io::AsyncReadExt;

    use crate::integrity::{ExpectedDigests, PutIntegrity, PutIntegrityInput};
    use crate::object::ByteLength;
    use crate::s3::write::Upload;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let integrity = PutIntegrity::new(PutIntegrityInput::default()).unwrap();

    for (length, seconds) in [(0, 60), (16 << 20, 188)] {
        let upload = Upload::new(
            tokio::io::repeat(0).take(length),
            Some(ByteLength::for_put(length).unwrap()),
            &integrity,
            || Ok(ExpectedDigests::default()),
        )
        .unwrap();

        let body = runtime.block_on(upload.stream(Arc::default())).unwrap();
        let config = super::upload_config(&body).build();
        let timeout = config.timeout_config().unwrap();
        assert_eq!(timeout.connect_timeout(), Some(Duration::from_secs(5)));
        assert_eq!(
            timeout.operation_timeout(),
            Some(Duration::from_secs(seconds))
        );
    }
}

#[test]
fn missing_credentials_block_delivery_but_provider_outages_are_retryable() {
    use aws_credential_types::provider::error::CredentialsError;
    use aws_sdk_s3::error::{ConnectorError, SdkError};
    use aws_sdk_s3::operation::put_object::PutObjectError;

    let classify = |cause: CredentialsError| {
        let failure = ConnectorError::other(Box::new(cause), None);
        super::service_error(&SdkError::<PutObjectError>::dispatch_failure(failure))
    };

    for error in [
        CredentialsError::not_loaded_no_source(),
        CredentialsError::invalid_configuration("missing profile"),
    ] {
        assert!(matches!(classify(error), Error::BeforeDispatch));
    }

    let temporary = CredentialsError::provider_error("service unavailable");
    assert!(matches!(classify(temporary), Error::Unavailable));
}

fn response(status: u16, extra: &[(&str, &str)]) -> Attempt {
    let origin = Origin::new(
        "field-photos".into(),
        "012345678901".into(),
        "us-east-1".into(),
        "s3.us-east-1.amazonaws.com",
        None,
    );

    let mut headers = Headers::from([
        ("content-length".into(), "4".into()),
        (
            "last-modified".into(),
            "Fri, 09 Feb 2024 12:00:00 GMT".into(),
        ),
        ("etag".into(), "\"098f6bcd4621d373cade4e832627b4f6\"".into()),
        ("x-amz-server-side-encryption".into(), "AES256".into()),
    ]);

    for (name, value) in extra {
        headers.insert((*name).into(), (*value).into());
    }

    let attempt = origin.attempt(false);
    attempt.response.set((status, headers)).unwrap();
    attempt
}

#[test]
fn a_ranged_get_must_describe_the_selected_bytes_exactly() {
    let range = ByteRange::parse("bytes=-4").unwrap();
    let valid = response(206, &[("content-range", "bytes 5-8/9")]);
    let facts = valid.facts(Some(&range), false).unwrap();
    assert_eq!((facts.offset, facts.content_length, facts.total), (5, 4, 9));

    for attempt in [
        response(200, &[]),
        response(200, &[("content-range", "bytes 5-8/9")]),
        response(206, &[]),
        response(206, &[("content-range", "bytes 4-7/9")]),
        response(206, &[("content-range", "bytes 5-8/*")]),
        response(
            206,
            &[("content-range", "bytes 5-8/9"), ("content-length", "3")],
        ),
    ] {
        assert!(matches!(
            attempt.facts(Some(&range), false),
            Err(Error::InvalidResponse)
        ));
    }
}

#[test]
fn ranged_head_validates_content_range_even_on_status_200() {
    let range = ByteRange::parse("bytes=-4").unwrap();

    for status in [200, 206] {
        let valid = response(status, &[("content-range", "bytes 5-8/9")]);
        let facts = valid.facts(Some(&range), true).unwrap();
        assert_eq!((facts.offset, facts.content_length, facts.total), (5, 4, 9));

        let invalid = response(status, &[("content-range", "bytes 4-7/9")]);
        assert!(matches!(
            invalid.facts(Some(&range), true),
            Err(Error::InvalidResponse)
        ));
    }
}

#[test]
fn only_the_owned_fixture_allows_reuse_without_encryption() {
    let mut facts = response(200, &[]).facts(None, false).unwrap();
    facts.headers.remove("x-amz-server-side-encryption");
    assert!(!facts.eligible(false));
    assert!(facts.eligible(true));

    let kms = response(200, &[("x-amz-server-side-encryption", "aws:kms")]);
    let facts = kms.facts(None, false).unwrap();
    assert!(!facts.eligible(true));
}

#[test]
fn reuse_requires_an_ordinary_representation_and_a_strong_validator() {
    let full = |headers: &[(&str, &str)]| response(200, headers).facts(None, false).unwrap();
    assert!(full(&[]).eligible(false));

    for field in [
        ("cache-control", "private, No-Store"),
        ("x-amz-storage-class", "GLACIER"),
        ("x-amz-restore", "ongoing-request=\"false\""),
        ("x-amz-server-side-encryption", "aws:kms"),
        ("x-amz-checksum-type", "COMPOSITE"),
        ("x-amz-checksum-unknown", "value"),
        ("etag", "\"opaque\""),
    ] {
        assert!(!full(&[field]).eligible(false));
    }

    let opaque = ("etag", "\"opaque\"");
    assert!(!full(&[opaque, ("x-amz-version-id", "null")]).eligible(false));
    assert!(full(&[opaque, ("x-amz-version-id", "v1")]).eligible(false));
}
