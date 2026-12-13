use aws_sdk_s3::{
    Client,
    primitives::ByteStream,
    types::{Delete, ObjectIdentifier, Tag, Tagging},
};
use tokio::sync::Barrier;

use super::{Failure, missing, service};

pub(super) async fn conflict(writer: &Client, reader: &Client) -> Result<(), Failure> {
    let bucket = "reports";
    let key = "42";

    writer
        .put_object()
        .bucket(bucket)
        .key(key)
        .metadata("write-id", "B")
        .body(ByteStream::from_static(b"writer-B"))
        .send()
        .await?;

    let error = writer
        .put_object()
        .bucket(bucket)
        .key(key)
        .if_none_match("*")
        .metadata("write-id", "A")
        .body(ByteStream::from_static(b"writer-A"))
        .send()
        .await
        .err()
        .ok_or("competing create succeeded")?;

    assert!(service(&error, 412, "PreconditionFailed"));

    let read = reader.get_object().bucket(bucket).key(key).send().await?;

    assert!(
        read.metadata()
            .and_then(|values| values.get("write-id"))
            .is_some_and(|id| id == "B")
    );

    assert!(read.body.collect().await?.into_bytes().as_ref() == b"writer-B");
    Ok(())
}

pub(super) async fn rejected_put(
    writer: &Client,
    reader: &Client,
    key: &str,
) -> Result<(), Failure> {
    let error = writer
        .put_object()
        .bucket("photos")
        .key(key)
        .body(ByteStream::from_static(b"retry"))
        .send()
        .await
        .err()
        .ok_or("expected a rejection")?;

    assert!(service(&error, 500, "InternalError"));
    missing(reader, "photos", key).await
}

pub(super) async fn framing(writer: &Client, reader: &Client) -> Result<(), Failure> {
    use aws_sdk_s3::error::SdkError;

    rejected_put(writer, reader, "retry").await?;

    writer
        .put_object()
        .bucket("photos")
        .key("retry")
        .body(ByteStream::from_static(b"retry"))
        .send()
        .await?;

    let saved = reader
        .get_object()
        .bucket("photos")
        .key("retry")
        .send()
        .await?;

    assert!(saved.body.collect().await?.into_bytes().as_ref() == b"retry");

    let head = writer
        .head_object()
        .bucket("photos")
        .key("head")
        .send()
        .await;

    assert!(
        matches!(head, Err(SdkError::ServiceError(error)) if error.raw().status().as_u16() == 503)
    );

    for key in ["continue", "immediate"] {
        let error = writer
            .put_object()
            .bucket("photos")
            .key(key)
            .body(ByteStream::from(vec![0; 5 << 20]))
            .customize()
            .mutate_request(move |request| {
                if key == "continue" {
                    request.headers_mut().insert("expect", "100-continue");
                } else {
                    request.headers_mut().remove("expect");
                }
            })
            .send()
            .await
            .err()
            .ok_or("large PUT succeeded")?;

        assert!(service(&error, 503, "SlowDown"));
        missing(reader, "photos", key).await?;
    }

    Ok(())
}

pub(super) async fn conditions(writer: &Client, reader: &Client) -> Result<(), Failure> {
    let bucket = "photos";
    let key = "conditional";
    let start = Barrier::new(2);

    let write = async |client: &Client, value: &'static str| {
        start.wait().await;

        client
            .put_object()
            .bucket(bucket)
            .key(key)
            .if_none_match("*")
            .metadata("write-id", value)
            .body(ByteStream::from_static(value.as_bytes()))
            .send()
            .await
    };

    let (first, second) = tokio::join!(write(writer, "A"), write(reader, "B"));

    let (winner, rejected) = match (first, second) {
        (Ok(_), Err(error)) => ("A", error),
        (Err(error), Ok(_)) => ("B", error),
        _ => return Err("expected one successful create".into()),
    };

    assert!(service(&rejected, 412, "PreconditionFailed"));

    let stale = writer
        .put_object()
        .bucket(bucket)
        .key(key)
        .if_match("\"stale\"")
        .body(ByteStream::from_static(b"stale"))
        .send()
        .await
        .err()
        .ok_or("stale PUT succeeded")?;

    assert!(service(&stale, 412, "PreconditionFailed"));

    let response = reader.get_object().bucket(bucket).key(key).send().await?;

    assert!(
        response
            .metadata()
            .and_then(|values| values.get("write-id"))
            .is_some_and(|id| id == winner)
    );

    assert!(response.body.collect().await?.into_bytes().as_ref() == winner.as_bytes());

    writer
        .delete_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await?;

    writer
        .put_object()
        .bucket(bucket)
        .key(key)
        .if_none_match("*")
        .body(ByteStream::from_static(b"new"))
        .send()
        .await?;

    Ok(())
}

pub(super) async fn integrity(sdk: &Client) -> Result<(), Failure> {
    let bucket = "photos";
    let key = "objects/a";

    let put = sdk
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from_static(b"abcdef"))
        .send()
        .await?;

    assert!(put.checksum_crc32().is_some());

    let error = sdk
        .put_object()
        .bucket(bucket)
        .key(key)
        .checksum_crc32("AAAAAA==")
        .body(ByteStream::from_static(b"changed"))
        .send()
        .await
        .err()
        .ok_or("incorrect digest accepted")?;

    assert!(service(&error, 400, "BadDigest"));

    let read = sdk.get_object().bucket(bucket).key(key).send().await?;
    assert!(read.body.collect().await?.into_bytes().as_ref() == b"abcdef");

    let partial = sdk
        .get_object()
        .bucket(bucket)
        .key(key)
        .range("bytes=1-3")
        .send()
        .await?;

    assert!(partial.body.collect().await?.into_bytes().as_ref() == b"bcd");

    sdk.put_object()
        .bucket(bucket)
        .key("objects/b")
        .body(ByteStream::from_static(b""))
        .send()
        .await?;

    sdk.copy_object()
        .bucket(bucket)
        .key("objects/c/leaf")
        .copy_source("photos/objects/a")
        .send()
        .await?;

    let tag = Tag::builder().key("kind").value("copy").build()?;

    sdk.put_object_tagging()
        .bucket(bucket)
        .key("objects/c/leaf")
        .tagging(Tagging::builder().tag_set(tag).build()?)
        .send()
        .await?;

    let tags = sdk
        .get_object_tagging()
        .bucket(bucket)
        .key("objects/c/leaf")
        .send()
        .await?;

    assert!(tags.tag_set().len() == 1 && tags.tag_set()[0].value() == "copy");

    let mut pages = sdk
        .list_objects_v2()
        .bucket(bucket)
        .prefix("objects/")
        .delimiter("/")
        .max_keys(1)
        .into_paginator()
        .send();

    let mut keys = Vec::new();
    let mut groups = Vec::new();

    while let Some(page) = pages.next().await {
        let page = page?;

        keys.extend(
            page.contents()
                .iter()
                .filter_map(|object| object.key().map(str::to_owned)),
        );

        groups.extend(
            page.common_prefixes()
                .iter()
                .filter_map(|group| group.prefix().map(str::to_owned)),
        );

        assert!(keys.len() + groups.len() <= 3);
    }

    assert!(keys == ["objects/a", "objects/b"] && groups == ["objects/c/"]);

    let delete = Delete::builder()
        .objects(
            ObjectIdentifier::builder()
                .key(key)
                .e_tag("\"stale\"")
                .build()?,
        )
        .objects(ObjectIdentifier::builder().key("objects/b").build()?)
        .build()?;

    let result = sdk
        .delete_objects()
        .bucket(bucket)
        .delete(delete)
        .send()
        .await?;

    assert!(result.errors().len() == 1 && result.errors()[0].code() == Some("PreconditionFailed"));
    assert!(result.deleted().len() == 1 && result.deleted()[0].key() == Some("objects/b"));
    Ok(())
}
