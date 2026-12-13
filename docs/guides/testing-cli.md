---
description: Run a program against a disposable S3 endpoint.
---

# Test S3 uploads with the CLI

Run a program against a disposable S3 endpoint. The experimental
`mikrio test run` command creates a store, starts the program, and checks the
expected requests when it exits.

## Prepare the upload

[Build the CLI archive](../building.md#native-distributions) and
[install it on your PATH](../operations.md#cli). In a fresh virtual environment,
install boto3 and save [`retry.json`](../../examples/scenarios/retry.json) in
the working directory. This [scenario](testing.md#retry-an-upload) creates the
`photos` bucket and rejects the first PUT to `cover.jpg`.

```sh
python -m pip install boto3==1.44.18
```

Save this as [`retry_upload.py`](../../examples/python/retry_upload.py). The
script reads the endpoint, region, credentials, and addressing mode from the
child's environment. It checks the first error, retries the PUT, and reads the
object back.

```python
--8<-- "examples/python/retry_upload.py"
```

## Run the program

```sh
mikrio test run --scenario retry.json -- python retry_upload.py
```

A successful run exits with status 0. A failing program keeps its exit status.
If the program succeeds but misses a rule, the CLI exits with status 1. To skip
faults, use `--bucket photos` in place of `--scenario retry.json` with a program
that expects the first upload to succeed.

The child inherits the standard streams. The CLI clears inherited `AWS_*`
variables and disables metadata lookup. Keep shared AWS configuration out of the
test and restrict networking to loopback.

## Control the fixture from a test

To add rules or [read the journal](testing.md#read-the-journal) during a test,
start `mikrio test stdio` with private pipes. Send one UTF-8 JSON object per
line on stdin, up to 512 KiB including the newline. Flush each command, read its
reply on stdout, and drain stderr separately.

Send this line to open an empty fixture. The reply contains temporary
credentials. Keep it private.

```text
{"schemaVersion":1,"id":1,"op":"open","args":{"scenario":{"schemaVersion":1}}}
```

Use increasing integer IDs from 1 through 2147483647, including after a rejected
command. Check the echoed version and ID, then handle `result` or `error`. If a
reply is lost, fail the test and discard the session.

| Command  | What to send or check                                         |
| -------- | ------------------------------------------------------------- |
| `open`   | Pass one scenario in `args.scenario`.                         |
| `arm`    | Add a rule in `args.rule` before sending the request.         |
| `events` | Pass filters and the page cursor in `args`.                   |
| `verify` | Check the rules without closing the fixture.                  |
| `close`  | Check `closed` and the final rule counts, then wait for exit. |

The [Go example](../../tests/sdk/go/pipe_test.go) uses `t.Cleanup` to close the
client and wait for the CLI. See the
[Java, .NET, and AWS CLI examples](../../SUPPORT.md#s3-testing-preview) for
other clients.
