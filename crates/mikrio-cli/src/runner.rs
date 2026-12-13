//! One child owns the use of one disposable fixture. Only the child writes stdout.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};

use clap::ArgMatches;
use mikrio::testing::{S3Connection, S3Test, S3TestErrorCode, Scenario};
use tokio::process::{Child, Command};

use crate::Shutdown;
use crate::stdio::diagnostic;

pub(super) fn run(values: ArgMatches) -> ExitCode {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();

    let status = runtime
        .and_then(|runtime| runtime.block_on(execute(values)))
        .unwrap_or_else(|_| {
            diagnostic("S3 test runner failed");
            1
        });

    #[cfg(unix)]
    {
        ExitCode::from(u8::try_from(status).unwrap_or(1))
    }

    #[cfg(windows)]
    {
        // Stable ExitCode accepts only u8. The runtime, child and fixture
        // have all settled before propagating the full Windows exit code.
        #[expect(clippy::exit, reason = "preserve the native child status on Windows")]
        std::process::exit(status)
    }
}

async fn execute(mut values: ArgMatches) -> io::Result<i32> {
    let mut shutdown = Shutdown::register()?;

    let mut program = values
        .remove_many::<OsString>("program")
        .into_iter()
        .flatten();

    let Some(executable) = program.next().filter(|value| !value.is_empty()) else {
        diagnostic("Missing S3 test program");
        return Ok(2);
    };

    let builder = if let Some(path) = values.remove_one::<PathBuf>("scenario") {
        let read = tokio::task::spawn_blocking(move || scenario(&path));

        let Some(scenario) = shutdown.settle(read).await? else {
            diagnostic("Invalid S3 test scenario");
            return Ok(2);
        };

        S3Test::builder().scenario(scenario)
    } else {
        let buckets = values.remove_many::<String>("bucket").into_iter().flatten();
        S3Test::builder().buckets(buckets)
    };

    if shutdown.is_requested().await {
        return Ok(1);
    }

    let fixture = match shutdown.settle(builder.start()).await {
        Ok(fixture) => fixture,
        Err(error) => {
            report(error.code());

            if let Some((cleanup, setup)) = error.cleanup().zip(error.open_error()) {
                report(setup);

                shutdown
                    .settle(cleanup.close())
                    .await
                    .map_err(io::Error::other)?;
            }

            return Ok(match error.code() {
                S3TestErrorCode::InvalidScenario | S3TestErrorCode::DuplicateRule => 2,
                _ => 1,
            });
        }
    };

    let result = if shutdown.is_requested().await {
        Ok(1)
    } else {
        let mut command = Command::new(executable);
        command.args(program).kill_on_drop(true);
        configure(&mut command, &fixture.connection());
        run_child(command, &mut shutdown).await
    };

    finish(&fixture, &mut shutdown, result).await
}

// Never propagate an application error until verification and disposal
// have both had a chance to report their own failures.
async fn finish(
    fixture: &S3Test,
    shutdown: &mut Shutdown,
    result: io::Result<i32>,
) -> io::Result<i32> {
    let closed = shutdown.settle(fixture.close()).await;

    if let Err(error) = &closed {
        if let Some(verification) = error.verification_error() {
            report(verification);
        }

        if !error.closed() {
            report(error.code());
        }
    }

    let status = result?;

    if status != 0 {
        return Ok(status);
    }

    Ok(i32::from(closed.is_err() || shutdown.is_requested().await))
}

fn report(code: S3TestErrorCode) {
    diagnostic(&format!("S3 test failed: {}", code.as_str()));
}

fn scenario(path: &Path) -> Option<Scenario> {
    if !path.is_file() {
        return None;
    }

    let mut bytes = Vec::new();

    File::open(path)
        .ok()?
        .take(256 * 1024 + 1)
        .read_to_end(&mut bytes)
        .ok()?;

    Scenario::from_json(&bytes).ok()
}

fn configure(command: &mut Command, connection: &S3Connection) {
    for (name, _) in std::env::vars_os() {
        if name
            .as_encoded_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"AWS_"))
        {
            command.env_remove(name);
        }
    }

    let credentials = connection.credentials();

    command
        .env("MIKRIO_S3_ENDPOINT", connection.endpoint())
        .env("MIKRIO_S3_REGION", connection.region())
        .env("MIKRIO_S3_ACCESS_KEY_ID", credentials.access_key_id())
        .env(
            "MIKRIO_S3_SECRET_ACCESS_KEY",
            credentials.secret_access_key(),
        )
        .env("MIKRIO_S3_PATH_STYLE", "true")
        .env("AWS_EC2_METADATA_DISABLED", "true");
}

async fn run_child(mut command: Command, shutdown: &mut Shutdown) -> io::Result<i32> {
    let mut child = command.spawn()?;

    let result = tokio::select! {
        status = child.wait() => status,
        () = shutdown.wait() => {
            cancel(&mut child, shutdown);
            child.wait().await
        }
    };

    match result {
        Ok(status) => Ok(exit_status(status)),
        Err(error) => {
            child.kill().await?;
            Err(error)
        }
    }
}

fn cancel(child: &mut Child, shutdown: &Shutdown) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, kill_process};

        // The child has not been reaped. Its PID cannot belong to another process.
        if let Some(id) = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            && kill_process(id, shutdown.signal()).is_ok()
        {
            return;
        }
    }

    #[cfg(windows)]
    let _ = shutdown;

    if child.start_kill().is_err() {
        diagnostic("S3 test child cancellation failed");
    }
}

fn exit_status(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }

    status.code().unwrap_or(1)
}

#[cfg(test)]
mod tests;
