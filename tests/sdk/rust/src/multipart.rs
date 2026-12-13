use aws_sdk_s3::{
    Client,
    error::SdkError,
    operation::upload_part::UploadPartError,
    primitives::ByteStream,
    types::{ChecksumAlgorithm, ChecksumType, CompletedMultipartUpload, CompletedPart},
};

use super::{Failure, missing, service, suppressed};

pub(super) async fn complete(sdk: &Client) -> Result<(), Failure> {
    let bucket = "photos";
    let key = "video.mp4";

    let created = sdk
        .create_multipart_upload()
        .bucket(bucket)
        .key(key)
        .checksum_algorithm(ChecksumAlgorithm::Crc32)
        .checksum_type(ChecksumType::Composite)
        .send()
        .await?;

    let upload_id = created.upload_id().ok_or("missing upload")?;

    let part = |number: i32, body: Vec<u8>| async move {
        let reply = sdk
            .upload_part()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .part_number(number)
            .checksum_algorithm(ChecksumAlgorithm::Crc32)
            .body(body.into())
            .send()
            .await?;

        assert!(reply.e_tag.is_some() && reply.checksum_crc32.is_some());

        Ok::<_, SdkError<UploadPartError>>(
            CompletedPart::builder()
                .part_number(number)
                .set_e_tag(reply.e_tag)
                .set_checksum_crc32(reply.checksum_crc32)
                .build(),
        )
    };

    let size = 5 * 1024 * 1024;
    let (first, second) = tokio::try_join!(part(1, vec![1; size]), part(2, vec![2; size]))?;

    for _ in 0..2 {
        assert!(service(
            &part(3, vec![3])
                .await
                .err()
                .ok_or("third part succeeded early")?,
            503,
            "SlowDown"
        ));
    }

    let parts = CompletedMultipartUpload::builder()
        .parts(first)
        .parts(second)
        .parts(part(3, vec![3]).await?)
        .build();

    let complete = || {
        sdk.complete_multipart_upload()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .multipart_upload(parts.clone())
            .send()
    };

    assert!(suppressed(
        &complete().await.err().ok_or("completion reply delivered")?
    ));

    let readback = || async {
        let response = sdk.get_object().bucket(bucket).key(key).send().await?;
        let bytes = response.body.collect().await?.into_bytes();

        assert!(
            bytes.len() == 2 * size + 1
                && bytes[..size].iter().all(|&byte| byte == 1)
                && bytes[size..2 * size].iter().all(|&byte| byte == 2)
                && bytes[2 * size] == 3
        );

        assert!(
            sdk.list_multipart_uploads()
                .bucket(bucket)
                .send()
                .await?
                .uploads()
                .is_empty()
        );

        Ok::<(), Failure>(())
    };

    readback().await?;

    assert!(service(
        &complete()
            .await
            .err()
            .ok_or("completion replay succeeded")?,
        404,
        "NoSuchUpload"
    ));

    readback().await
}

pub(super) async fn lost_parts(sdk: &Client) -> Result<(), Failure> {
    let bucket = "photos";
    let key = "parts";

    let create = || {
        sdk.create_multipart_upload()
            .bucket(bucket)
            .key(key)
            .checksum_algorithm(ChecksumAlgorithm::Crc32)
            .send()
    };

    let pending = || sdk.list_multipart_uploads().bucket(bucket).send();

    let abort = |upload_id: &str| {
        sdk.abort_multipart_upload()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
    };

    assert!(suppressed(
        &create().await.err().ok_or("expected lost initiation")?
    ));

    let stranded = pending().await?;

    let [upload] = stranded.uploads() else {
        return Err("expected one stranded upload".into());
    };

    abort(upload.upload_id().ok_or("missing upload ID")?).await?;
    assert!(pending().await?.uploads().is_empty());
    let created = create().await?;
    let upload_id = created.upload_id().ok_or("missing upload ID")?;

    let part = |bytes| {
        sdk.upload_part()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .part_number(1)
            .checksum_algorithm(ChecksumAlgorithm::Crc32)
            .body(ByteStream::from_static(bytes))
            .send()
    };

    let list = || {
        sdk.list_parts()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
    };

    assert!(suppressed(
        &part(b"original").await.err().ok_or("expected lost part")?
    ));

    let before = list().await?;

    let [first] = before.parts() else {
        return Err("missing original part".into());
    };

    let replacement = part(b"replacement").await?;
    let after = list().await?;

    let [last] = after.parts() else {
        return Err("missing replacement part".into());
    };

    assert!(
        first.part_number() == Some(1)
            && last.part_number() == Some(1)
            && first.checksum_crc32().is_some()
            && last.checksum_crc32().is_some()
            && last.checksum_crc32() == replacement.checksum_crc32()
            && first.checksum_crc32() != last.checksum_crc32()
    );

    missing(sdk, bucket, key).await?;
    abort(upload_id).await?;
    assert!(pending().await?.uploads().is_empty());
    Ok(())
}
