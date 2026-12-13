package main

import (
	"bytes"
	"context"
	"errors"
	"strings"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	"github.com/aws/aws-sdk-go-v2/service/s3/types"
)

func completeMultipart(ctx context.Context, sdk *s3.Client) error {
	bucket, key := aws.String("photos"), aws.String("video.mp4")

	created, err := sdk.CreateMultipartUpload(ctx, &s3.CreateMultipartUploadInput{
		Bucket:            bucket,
		Key:               key,
		ChecksumAlgorithm: types.ChecksumAlgorithmCrc32,
		ChecksumType:      types.ChecksumTypeComposite,
	})

	if err != nil {
		return err
	}

	const size = 5 * 1024 * 1024
	bodies := [][]byte{bytes.Repeat([]byte{1}, size), bytes.Repeat([]byte{2}, size), {3}}

	part := func(number int32) (types.CompletedPart, error) {
		reply, err := sdk.UploadPart(ctx, &s3.UploadPartInput{
			Bucket:            bucket,
			Key:               key,
			UploadId:          created.UploadId,
			PartNumber:        &number,
			Body:              bytes.NewReader(bodies[number-1]),
			ChecksumAlgorithm: types.ChecksumAlgorithmCrc32,
		})

		if err != nil {
			return types.CompletedPart{}, err
		}

		if aws.ToString(reply.ETag) == "" || aws.ToString(reply.ChecksumCRC32) == "" {
			return types.CompletedPart{}, fail("missing part ETag or checksum")
		}

		return types.CompletedPart{
			PartNumber:    &number,
			ETag:          reply.ETag,
			ChecksumCRC32: reply.ChecksumCRC32,
		}, nil
	}

	parts := make([]types.CompletedPart, 3)
	done := make(chan error, 2)

	for i := range 2 {
		go func() {
			completed, err := part(int32(i + 1))
			parts[i] = completed
			done <- err
		}()
	}

	if err := errors.Join(<-done, <-done); err != nil {
		return err
	}

	for range 2 {
		_, err := part(3)

		if err := expectAPI(err, "SlowDown", 503); err != nil {
			return err
		}
	}

	parts[2], err = part(3)

	if err != nil {
		return err
	}

	complete := func() error {
		_, err := sdk.CompleteMultipartUpload(ctx, &s3.CompleteMultipartUploadInput{
			Bucket:          bucket,
			Key:             key,
			UploadId:        created.UploadId,
			MultipartUpload: &types.CompletedMultipartUpload{Parts: parts},
		})

		return err
	}

	err = complete()

	if !lostResponse(err) {
		return fail("expected lost completion response")
	}

	readback := func() error {
		response, err := sdk.GetObject(ctx, &s3.GetObjectInput{Bucket: bucket, Key: key})

		if err != nil {
			return err
		}

		body, err := readBody(response.Body, 2*size+1)

		if err != nil || !bytes.Equal(body, bytes.Join(bodies, nil)) {
			return fail("multipart readback mismatch")
		}

		pending, err := sdk.ListMultipartUploads(ctx, &s3.ListMultipartUploadsInput{Bucket: bucket})

		if err != nil || len(pending.Uploads) != 0 {
			return fail("remaining uploads")
		}

		return nil
	}

	if err := readback(); err != nil {
		return err
	}

	if err := expectAPI(complete(), "NoSuchUpload", 404); err != nil {
		return err
	}

	return readback()
}

func lostParts(ctx context.Context, sdk *s3.Client) error {
	bucket, key := aws.String("photos"), aws.String("parts")

	create := func() (*s3.CreateMultipartUploadOutput, error) {
		return sdk.CreateMultipartUpload(ctx, &s3.CreateMultipartUploadInput{
			Bucket:            bucket,
			Key:               key,
			ChecksumAlgorithm: types.ChecksumAlgorithmCrc32,
		})
	}

	abort := func(id *string) error {
		_, err := sdk.AbortMultipartUpload(ctx, &s3.AbortMultipartUploadInput{
			Bucket:   bucket,
			Key:      key,
			UploadId: id,
		})

		return err
	}

	pending := func() ([]types.MultipartUpload, error) {
		reply, err := sdk.ListMultipartUploads(ctx, &s3.ListMultipartUploadsInput{Bucket: bucket})

		if err != nil {
			return nil, err
		}

		return reply.Uploads, nil
	}

	_, err := create()

	if !lostResponse(err) {
		return fail("expected lost initiation")
	}

	stranded, err := pending()

	if err != nil || len(stranded) != 1 {
		return fail("stranded upload missing")
	}

	if err := abort(stranded[0].UploadId); err != nil {
		return err
	}

	remaining, err := pending()

	if err != nil || len(remaining) != 0 {
		return fail("stranded upload survived abort")
	}

	created, err := create()

	if err != nil {
		return err
	}

	part := func(body string) (*s3.UploadPartOutput, error) {
		return sdk.UploadPart(ctx, &s3.UploadPartInput{
			Bucket:            bucket,
			Key:               key,
			UploadId:          created.UploadId,
			PartNumber:        aws.Int32(1),
			Body:              strings.NewReader(body),
			ChecksumAlgorithm: types.ChecksumAlgorithmCrc32,
		})
	}

	stored := func() (string, error) {
		reply, err := sdk.ListParts(ctx, &s3.ListPartsInput{
			Bucket:   bucket,
			Key:      key,
			UploadId: created.UploadId,
		})

		if err != nil || len(reply.Parts) != 1 || aws.ToInt32(reply.Parts[0].PartNumber) != 1 ||
			reply.Parts[0].ChecksumCRC32 == nil {
			return "", fail("expected one stored part")
		}

		return *reply.Parts[0].ChecksumCRC32, nil
	}

	_, err = part("original")

	if !lostResponse(err) {
		return fail("expected lost part")
	}

	before, err := stored()

	if err != nil {
		return err
	}

	replacement, err := part("replacement")

	if err != nil {
		return err
	}

	after, err := stored()

	if err != nil || before == after || after != aws.ToString(replacement.ChecksumCRC32) {
		return fail("replacement mismatch")
	}

	_, err = sdk.HeadObject(ctx, &s3.HeadObjectInput{Bucket: bucket, Key: key})

	if err := expectAPI(err, "NotFound", 404); err != nil {
		return err
	}

	if err := abort(created.UploadId); err != nil {
		return err
	}

	remaining, err = pending()

	if err != nil || len(remaining) != 0 {
		return fail("replacement upload survived abort")
	}

	return nil
}
