package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"strings"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	smithyhttp "github.com/aws/smithy-go/transport/http"
)

func lostResponse(err error) bool {
	var send *smithyhttp.RequestSendError
	var response *smithyhttp.ResponseError

	if !errors.As(err, &send) || (errors.As(err, &response) && response.HTTPStatusCode() != 0) {
		return false
	}

	return errors.Is(send, io.EOF) || errors.Is(send, io.ErrUnexpectedEOF)
}

func pipeClients(input io.Reader, attempts int) (*fixture, error) {
	var settings struct {
		Endpoint, Region string
		PathStyle        bool
		Credentials      struct{ AccessKeyID, SecretAccessKey string }
	}

	if err := json.NewDecoder(input).Decode(&settings); err != nil ||
		settings.Region != "us-east-1" || !settings.PathStyle {
		return nil, fail("invalid fixture settings")
	}

	endpoint, err := loopbackEndpoint(settings.Endpoint, "http")

	if err != nil {
		return nil, err
	}

	credentials := settings.Credentials
	return fixtureClients(endpoint, endpoint, credentials.AccessKeyID, credentials.SecretAccessKey, nil, attempts)
}

func runPipeScenario(name string) error {
	attempts := 1

	if name == "automatic" || name == "exhausted" {
		attempts = 2
	} else if name == "default" {
		attempts = 0
	}

	clients, err := pipeClients(os.Stdin, attempts)

	if err != nil {
		return err
	}

	defer clients.close()

	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()

	switch name {
	case "clean":
		reply, err := clients.first.ListBuckets(ctx, &s3.ListBucketsInput{})

		if err != nil || len(reply.Buckets) != 0 {
			return fail("expected empty fixture")
		}

		return nil

	case "presign", "expiry":
		return presign(ctx, clients.first, name == "expiry")
	case "conflict":
		return competingWrite(ctx, clients)
	case "framing":
		return framing(ctx, clients)
	case "exhausted":
		return rejectedPut(ctx, clients, "cover.jpg")
	case "default", "automatic":
		return successfulPut(ctx, clients, "cover.jpg")
	case "retry", "lost-write":
		return conditionalWrite(ctx, clients, name == "lost-write")
	case "conditions":
		return conditionalRace(ctx, clients)
	case "integrity":
		checks := []func(context.Context, *fixture) error{
			nonseekableHTTP, seekableObjects, listingPages, readOptions, deleteBatch,
		}

		for _, check := range checks {
			if err := check(ctx, clients); err != nil {
				return err
			}
		}

		return nil

	case "lost-parts":
		return lostParts(ctx, clients.first)
	case "multipart":
		return completeMultipart(ctx, clients.first)
	default:
		return fail("unknown scenario")
	}
}

func presign(ctx context.Context, sdk *s3.Client, short bool) error {
	signer := s3.NewPresignClient(sdk)
	expiry := time.Minute

	if short {
		expiry = 2 * time.Second
	}

	options := func(config *s3.PresignOptions) { config.Expires = expiry }
	bucket, key := aws.String("photos"), aws.String("signed")
	get, err := signer.PresignGetObject(ctx, &s3.GetObjectInput{Bucket: bucket, Key: key}, options)

	if err != nil {
		return err
	}

	read := map[string]any{"url": get.URL, "headers": map[string]string{}}

	if short {
		return json.NewEncoder(os.Stdout).Encode(read)
	}

	put, err := signer.PresignPutObject(ctx, &s3.PutObjectInput{
		Bucket:   bucket,
		Key:      key,
		Metadata: map[string]string{"write-id": "signed"},
	}, options)

	if err != nil {
		return err
	}

	headers := map[string]string{}

	for key := range put.SignedHeader {
		headers[strings.ToLower(key)] = put.SignedHeader.Get(key)
	}

	return json.NewEncoder(os.Stdout).Encode(map[string]any{
		"get": read,
		"put": map[string]any{"url": put.URL, "headers": headers},
	})
}

func competingWrite(ctx context.Context, clients *fixture) error {
	bucket, key := aws.String("reports"), aws.String("42")

	_, err := clients.peer.PutObject(ctx, &s3.PutObjectInput{
		Bucket:   bucket,
		Key:      key,
		Body:     strings.NewReader("writer-B"),
		Metadata: map[string]string{"write-id": "B"},
	})

	if err != nil {
		return err
	}

	_, err = clients.first.PutObject(ctx, &s3.PutObjectInput{
		Bucket:      bucket,
		Key:         key,
		Body:        strings.NewReader("writer-A"),
		IfNoneMatch: aws.String("*"),
		Metadata:    map[string]string{"write-id": "A"},
	})

	if err := expectAPI(err, "PreconditionFailed", 412); err != nil {
		return err
	}

	reply, err := clients.peer.GetObject(ctx, &s3.GetObjectInput{Bucket: bucket, Key: key})

	if err != nil {
		return err
	}

	body, err := readBody(reply.Body, 8)

	if err != nil || string(body) != "writer-B" || reply.Metadata["write-id"] != "B" {
		return fail("competing write mismatch")
	}

	return nil
}

func rejectedPut(ctx context.Context, clients *fixture, name string) error {
	bucket, key := aws.String("photos"), aws.String(name)

	_, err := clients.first.PutObject(ctx, &s3.PutObjectInput{
		Bucket: bucket,
		Key:    key,
		Body:   strings.NewReader("retry"),
	})

	if err := expectAPI(err, "InternalError", 500); err != nil {
		return err
	}

	_, err = clients.peer.HeadObject(ctx, &s3.HeadObjectInput{Bucket: bucket, Key: key})
	return expectAPI(err, "NotFound", 404)
}

func successfulPut(ctx context.Context, clients *fixture, name string) error {
	bucket, key := aws.String("photos"), aws.String(name)

	if _, err := clients.first.PutObject(ctx, &s3.PutObjectInput{
		Bucket: bucket,
		Key:    key,
		Body:   strings.NewReader("retry"),
	}); err != nil {
		return err
	}

	response, err := clients.peer.GetObject(ctx, &s3.GetObjectInput{Bucket: bucket, Key: key})

	if err != nil {
		return err
	}

	body, err := readBody(response.Body, 5)

	if err != nil || string(body) != "retry" {
		return fail("automatic retry readback mismatch")
	}

	return nil
}

func framing(ctx context.Context, clients *fixture) error {
	if err := rejectedPut(ctx, clients, "retry"); err != nil {
		return err
	}

	if err := successfulPut(ctx, clients, "retry"); err != nil {
		return err
	}

	bucket := aws.String("photos")
	_, err := clients.first.HeadObject(ctx, &s3.HeadObjectInput{Bucket: bucket, Key: aws.String("head")})
	var response *smithyhttp.ResponseError

	if !errors.As(err, &response) || response.HTTPStatusCode() != 503 {
		return fail("expected a rejected HEAD")
	}

	payload := make([]byte, 5<<20)

	for _, key := range []string{"continue", "immediate"} {
		_, err := clients.first.PutObject(ctx, &s3.PutObjectInput{
			Bucket: bucket,
			Key:    &key,
			Body:   bytes.NewReader(payload),
		}, func(options *s3.Options) {
			if key == "immediate" {
				options.ContinueHeaderThresholdBytes = -1
			} else {
				options.ContinueHeaderThresholdBytes = 1
			}
		})

		if err := expectAPI(err, "SlowDown", 503); err != nil {
			return err
		}

		_, err = clients.peer.HeadObject(ctx, &s3.HeadObjectInput{Bucket: bucket, Key: &key})

		if err := expectAPI(err, "NotFound", 404); err != nil {
			return err
		}
	}

	return nil
}

func conditionalWrite(ctx context.Context, clients *fixture, loss bool) error {
	bucket, key, payload := "photos", "cover.jpg", "retry"

	if loss {
		bucket, key, payload = "reports", "42", "writer-A"
	}

	put := func() error {
		_, err := clients.first.PutObject(ctx, &s3.PutObjectInput{
			Bucket:      &bucket,
			Key:         &key,
			IfNoneMatch: aws.String("*"),
			Body:        strings.NewReader(payload),
			Metadata:    map[string]string{"write-id": "A"},
		})

		return err
	}

	err := put()

	if loss {
		if !lostResponse(err) {
			return fail("expected lost PUT response")
		}

		if err := expectAPI(put(), "PreconditionFailed", 412); err != nil {
			return err
		}
	} else {
		if err := expectAPI(err, "SlowDown", 503); err != nil {
			return err
		}

		_, err = clients.peer.HeadObject(ctx, &s3.HeadObjectInput{Bucket: &bucket, Key: &key})

		if err := expectAPI(err, "NotFound", 404); err != nil {
			return err
		}

		if err := put(); err != nil {
			return err
		}
	}

	head, err := clients.peer.HeadObject(ctx, &s3.HeadObjectInput{Bucket: &bucket, Key: &key})

	if err != nil || head.Metadata["write-id"] != "A" {
		return fail("HEAD metadata mismatch")
	}

	response, err := clients.peer.GetObject(ctx, &s3.GetObjectInput{Bucket: &bucket, Key: &key})

	if err != nil {
		return err
	}

	body, err := readBody(response.Body, len(payload))

	if err != nil || string(body) != payload || response.Metadata["write-id"] != "A" {
		return fail("readback mismatch")
	}

	return nil
}

func conditionalRace(ctx context.Context, clients *fixture) error {
	type outcome struct {
		id  string
		err error
	}

	bucket, key := aws.String("photos"), aws.String("conditional")
	ready := make(chan struct{}, 2)
	start := make(chan struct{})
	results := make(chan outcome, 2)

	for i, sdk := range []*s3.Client{clients.first, clients.peer} {
		go func() {
			id := []string{"A", "B"}[i]
			ready <- struct{}{}
			<-start

			_, err := sdk.PutObject(ctx, &s3.PutObjectInput{
				Bucket:      bucket,
				Key:         key,
				IfNoneMatch: aws.String("*"),
				Body:        strings.NewReader(id),
				Metadata:    map[string]string{"write-id": id},
			})

			results <- outcome{id, err}
		}()
	}

	<-ready
	<-ready
	close(start)

	first, second := <-results, <-results

	if first.err != nil {
		first, second = second, first
	}

	if first.err != nil || expectAPI(second.err, "PreconditionFailed", 412) != nil {
		return fail("conditional race outcome mismatch")
	}

	_, err := clients.first.PutObject(ctx, &s3.PutObjectInput{
		Bucket:  bucket,
		Key:     key,
		IfMatch: aws.String(`"stale"`),
		Body:    strings.NewReader("changed"),
	})

	if err := expectAPI(err, "PreconditionFailed", 412); err != nil {
		return err
	}

	reply, err := clients.peer.GetObject(ctx, &s3.GetObjectInput{Bucket: bucket, Key: key})

	if err != nil {
		return err
	}

	body, err := readBody(reply.Body, 1)

	if err != nil || string(body) != first.id || reply.Metadata["write-id"] != first.id {
		return fail("conditional winner mismatch")
	}

	if err := clients.remove(*key); err != nil {
		return err
	}

	_, err = clients.first.PutObject(ctx, &s3.PutObjectInput{
		Bucket:      bucket,
		Key:         key,
		IfNoneMatch: aws.String("*"),
		Body:        strings.NewReader("new"),
	})

	return err
}
