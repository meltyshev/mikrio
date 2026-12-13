//go:build preview

package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"testing"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/service/s3"
)

type controller struct {
	input    *json.Encoder
	output   *bufio.Reader
	sequence int
}

func (pipe *controller) request(t *testing.T, operation string, args any) json.RawMessage {
	t.Helper()
	pipe.sequence++

	if err := pipe.input.Encode(map[string]any{
		"schemaVersion": 1,
		"id":            pipe.sequence,
		"op":            operation,
		"args":          args,
	}); err != nil {
		t.Fatal("controller write failed")
	}

	var reply struct {
		SchemaVersion, ID int
		Result, Error     json.RawMessage
	}

	line, err := pipe.output.ReadSlice('\n')

	if err != nil || json.Unmarshal(line, &reply) != nil || reply.ID != pipe.sequence ||
		reply.SchemaVersion != 1 || reply.Result == nil || reply.Error != nil {
		t.Fatal("controller command failed")
	}

	return reply.Result
}

func startFixture(t *testing.T) (*fixture, *controller) {
	t.Helper()

	// t.Context is canceled before cleanup. The child must still answer close.
	watchdog, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	t.Cleanup(cancel)

	command := exec.CommandContext(watchdog, os.Getenv("MIKRIO_CLI_TEST_BINARY"), "test", "stdio")
	command.Dir = t.TempDir()
	command.Env = append(os.Environ(), "TMPDIR="+command.Dir, "TEMP="+command.Dir, "TMP="+command.Dir)
	input, err := command.StdinPipe()

	if err != nil {
		t.Fatal("missing controller input")
	}

	output, err := command.StdoutPipe()

	if err != nil {
		t.Fatal("missing controller output")
	}

	var diagnostics bytes.Buffer
	command.Stderr = &diagnostics

	if err := command.Start(); err != nil {
		t.Fatal("fixture process did not start")
	}

	t.Cleanup(func() {
		input.Close()
		err := command.Wait()
		entries, readErr := os.ReadDir(command.Dir)

		if err != nil || diagnostics.Len() != 0 || readErr != nil || len(entries) != 0 {
			t.Error("fixture did not shut down cleanly")
			return
		}

		t.Log("fixture reaped")
	})

	pipe := &controller{input: json.NewEncoder(input), output: bufio.NewReaderSize(output, 512*1024)}

	opened := pipe.request(t, "open", map[string]any{
		"scenario": map[string]any{"schemaVersion": 1, "buckets": []string{"photos"}},
	})

	t.Cleanup(func() {
		var result struct{ Closed bool }

		if json.Unmarshal(pipe.request(t, "close", map[string]any{}), &result) != nil || !result.Closed {
			t.Error("unconfirmed close")
			return
		}

		t.Log("fixture closed")
	})

	clients, err := pipeClients(bytes.NewReader(opened), 1)

	if err != nil {
		t.Fatal("invalid fixture connection")
	}

	t.Cleanup(clients.close)
	return clients, pipe
}

func TestCleanupAfterFailure(t *testing.T) {
	if os.Getenv("MIKRIO_TEST_FAILURE") == "1" {
		startFixture(t)
		t.Fatal("intentional application failure")
	}

	child := exec.CommandContext(t.Context(), os.Args[0], "-test.run=^TestCleanupAfterFailure$", "-test.v")
	child.Env = append(os.Environ(), "MIKRIO_TEST_FAILURE=1")
	output, err := child.CombinedOutput()

	if err == nil || child.ProcessState == nil || child.ProcessState.ExitCode() != 1 ||
		!bytes.Contains(output, []byte("intentional application failure")) ||
		!bytes.Contains(output, []byte("fixture closed")) || !bytes.Contains(output, []byte("fixture reaped")) {
		t.Fatal("failed test did not verify and reap its fixture")
	}
}

func TestPrivateFixtures(t *testing.T) {
	for number := range 16 {
		t.Run(fmt.Sprintf("fixture-%02d", number), func(t *testing.T) {
			t.Parallel()
			clients, pipe := startFixture(t)
			ctx := t.Context()
			target := s3.GetObjectInput{Bucket: aws.String("photos"), Key: aws.String("shared")}
			stopped, stop := context.WithCancel(ctx)
			stop()

			response, err := clients.first.GetObject(stopped, &target)

			if err == nil {
				response.Body.Close()
				t.Fatal("canceled request succeeded")
			}

			if !errors.Is(err, context.Canceled) {
				t.Fatal("SDK lost the cancellation cause")
			}

			var page struct{ Items []json.RawMessage }

			if json.Unmarshal(pipe.request(t, "events", map[string]any{}), &page) != nil || page.Items == nil || len(page.Items) != 0 {
				t.Fatal("canceled request reached fixture")
			}

			pipe.request(t, "arm", map[string]any{"rule": map[string]any{
				"id":     "transient",
				"match":  map[string]string{"operation": "PutObject", "bucket": "photos"},
				"action": map[string]string{"type": "fail", "code": "SlowDown"},
			}})

			_, err = clients.first.PutObject(ctx, &s3.PutObjectInput{
				Bucket: target.Bucket,
				Key:    target.Key,
				Body:   bytes.NewReader([]byte{byte(number)}),
			})

			if err := expectAPI(err, "SlowDown", 503); err != nil {
				t.Fatal("expected a rejected write")
			}

			if _, err := clients.first.PutObject(ctx, &s3.PutObjectInput{
				Bucket: target.Bucket,
				Key:    target.Key,
				Body:   bytes.NewReader([]byte{byte(number)}),
			}); err != nil {
				t.Fatal("write failed")
			}

			get, err := clients.peer.GetObject(ctx, &target)

			if err != nil {
				t.Fatal("readback failed")
			}

			body, err := readBody(get.Body, 1)

			if err != nil || body[0] != byte(number) {
				t.Fatal("cross-fixture read")
			}

			if json.Unmarshal(pipe.request(t, "events", map[string]any{}), &page) != nil || len(page.Items) != 3 {
				t.Fatal("unexpected SDK attempts")
			}

			t.Logf("observed %d requests", len(page.Items))
		})
	}
}
