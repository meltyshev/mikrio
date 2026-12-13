//! Private JSON Lines controller. One worker owns both pipes. The runtime
//! continues to drive the listener while either pipe is blocked.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use mikrio::testing::parse_input;
use serde_json::Value;
use tokio::runtime::Handle;

use crate::Shutdown;

mod protocol;
mod reply;

use protocol::Session;

const FRAME_LIMIT: usize = 512 * 1024;

pub(super) fn run() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();

    runtime
        .and_then(|runtime| runtime.block_on(serve()))
        .unwrap_or_else(|_| {
            diagnostic("S3 test controller failed");
            ExitCode::FAILURE
        })
}

async fn serve() -> io::Result<ExitCode> {
    let mut shutdown = Shutdown::register()?;
    let cancellation = shutdown.cancellation();
    let runtime = Handle::current();
    let (sender, receiver) = tokio::sync::oneshot::channel();

    let worker = std::thread::Builder::new()
        .name("mikrio-test-stdio".into())
        .spawn(move || {
            let result = control(&runtime, &cancellation);
            let _delivery = sender.send(result);
        })?;

    #[cfg(windows)]
    let cancellation = shutdown.cancellation();
    #[cfg(windows)]
    let receiver = crate::input::windows::settle(receiver, &worker, &cancellation);

    let result = shutdown.settle(receiver).await;
    worker.join().map_err(|_| io::Error::other("pipe worker"))?;
    result.map_err(io::Error::other)?
}

fn control(runtime: &Handle, canceled: &AtomicBool) -> io::Result<ExitCode> {
    let mut input = BufReader::new(Input(canceled));
    let output = output()?;
    let mut session = Session::default();
    let mut line = Vec::new();
    let limit = u64::try_from(FRAME_LIMIT).map_err(io::Error::other)?;

    loop {
        line.clear();

        let read = input.by_ref().take(limit).read_until(b'\n', &mut line);

        if canceled.load(Ordering::Acquire) || matches!(read, Err(_) | Ok(0)) {
            break;
        }

        let Some((id, request)) = parse(&line) else {
            runtime.block_on(session.shutdown());
            diagnostic("Invalid S3 test frame");
            return Ok(ExitCode::from(2));
        };

        // Never abandon acquisition or disposal when a signal races a command.
        let reply = runtime.block_on(session.execute(id, &request));
        let exit = reply.exit;

        if send(&output, canceled, &reply.bytes(id)).is_err() {
            if exit.is_none() {
                runtime.block_on(session.shutdown());
            }

            reply.report_failure();
            return Ok(ExitCode::FAILURE);
        }

        if let Some(code) = exit {
            return Ok(code);
        }
    }

    runtime.block_on(session.shutdown());
    Ok(ExitCode::FAILURE)
}

fn parse(line: &[u8]) -> Option<(u64, Value)> {
    let request = parse_input(line.strip_suffix(b"\n")?).ok()?;
    let id = request["id"].as_u64()?;
    (1..=2_147_483_647).contains(&id).then_some((id, request))
}

struct Input<'a>(&'a AtomicBool);

impl Read for Input<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let stdin = io::stdin();

        #[cfg(unix)]
        {
            // This process has a single reader. Bypass stdin's own read-ahead
            // so buffered bytes never wait for another readiness notification.
            wait(&stdin, rustix::event::PollFlags::IN, self.0)?;
            Ok(rustix::io::read(&stdin, bytes)?)
        }

        #[cfg(windows)]
        {
            check(self.0)?;
            stdin.lock().read(bytes)
        }
    }
}

fn output() -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;

        Ok(io::stdout().as_fd().try_clone_to_owned()?.into())
    }

    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;

        Ok(io::stdout().as_handle().try_clone_to_owned()?.into())
    }
}

pub(super) fn diagnostic(message: &str) {
    // A saturated diagnostic pipe must not hold up process exit.
    #[cfg(unix)]
    let _reported = nonblocking(&io::stderr(), || writeln!(io::stderr(), "{message}"));
    #[cfg(windows)]
    let _reported = writeln!(io::stderr(), "{message}");
}

#[cfg(unix)]
fn nonblocking(
    fd: &impl std::os::fd::AsFd,
    write: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

    // Duplicates share status flags with the parent's descriptor.
    let flags = fcntl_getfl(fd)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    let result = write();
    fcntl_setfl(fd, flags)?;
    result
}

fn send(output: &File, canceled: &AtomicBool, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > FRAME_LIMIT {
        return Err(io::Error::other("oversized reply"));
    }

    #[cfg(unix)]
    let result = nonblocking(output, || write_reply(output, canceled, bytes));
    #[cfg(windows)]
    let result = write_reply(output, canceled, bytes);

    result
}

fn write_reply(mut output: &File, canceled: &AtomicBool, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        check(canceled)?;

        match output.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            #[cfg(unix)]
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait(output, rustix::event::PollFlags::OUT, canceled)?;
            }
            Err(error) => return Err(error),
        }
    }

    output.flush()
}

fn check(canceled: &AtomicBool) -> io::Result<()> {
    if canceled.load(Ordering::Acquire) {
        return Err(io::Error::other("interrupted"));
    }

    Ok(())
}

#[cfg(unix)]
fn wait(
    fd: &impl std::os::fd::AsFd,
    flags: rustix::event::PollFlags,
    canceled: &AtomicBool,
) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let interval = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };

    let stdin = io::stdin();
    let mut descriptors = [PollFd::new(fd, flags), PollFd::new(&stdin, PollFlags::IN)];

    // On a backed-up reply, also notice a parent that closes only stdin.
    let mut count = if flags == PollFlags::OUT { 2 } else { 1 };

    loop {
        check(canceled)?;

        match poll(&mut descriptors[..count], Some(&interval)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) if !descriptors[0].revents().is_empty() => return Ok(()),
            Ok(_) => {
                if descriptors[1].revents().contains(PollFlags::HUP)
                    || rustix::io::ioctl_fionread(&stdin)? == 0
                {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }

                // Leave queued input for the reader after this reply.
                count = 1;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
