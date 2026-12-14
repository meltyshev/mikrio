//! Child process ownership shared by the two foreground launchers.

use std::io;
use std::process::{ExitCode, ExitStatus};

use tokio::process::{Child, Command};

use crate::Shutdown;
use crate::stdio::diagnostic;

pub(super) fn exit_code(status: i32) -> ExitCode {
    #[cfg(unix)]
    {
        ExitCode::from(u8::try_from(status).unwrap_or(1))
    }

    #[cfg(windows)]
    {
        // Stable ExitCode accepts only u8. The runtime, child and listener
        // have all settled before propagating the full Windows exit code.
        #[expect(clippy::exit, reason = "preserve the native child status on Windows")]
        std::process::exit(status)
    }
}

pub(super) fn clear_aws(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if name
            .as_encoded_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"AWS_"))
        {
            command.env_remove(name);
        }
    }
}

pub(super) async fn run(
    mut command: Command,
    shutdown: &mut Shutdown,
    stopped: impl Future<Output = ()>,
) -> io::Result<i32> {
    let mut child = command.spawn()?;

    let result = tokio::select! {
        status = child.wait() => status,
        () = stopped => {
            child.kill().await?;
            return Ok(1);
        }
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
        diagnostic("S3 child cancellation failed");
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
