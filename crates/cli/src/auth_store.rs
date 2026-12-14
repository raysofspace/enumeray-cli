use crate::auth::Deadline;
use crate::local::{self, Dir};
use crate::{Error, Result};
use rustix::fs::{self, FlockOperation};
use rustix::io::Errno;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

const SERVICE: &str = "enumeray-v2";
const PAUSE: Duration = Duration::from_millis(10);

pub(crate) fn unavailable() -> Error {
    Error::local(
        "Could not access the OS credential store. Configure your credential store and sign in.",
    )
}

fn remaining(deadline: Deadline, stopped: &AtomicBool) -> Result<Duration> {
    if stopped.load(Ordering::Acquire) {
        return Err(unavailable());
    }
    deadline.remaining().map_err(|_| unavailable())
}

pub(crate) fn lock(origin: &str, deadline: Deadline, stopped: &AtomicBool) -> Result<File> {
    #[cfg(target_os = "linux")]
    let temporary = Path::new("/tmp");
    #[cfg(target_os = "macos")]
    let temporary = Path::new("/private/tmp");
    let uid = rustix::process::geteuid().as_raw();
    // This directory is shared by this OS user across XDG roots and workspaces.
    let directory = Dir::open(temporary, false)?.ensure(format!("enumeray-v2-{uid}"))?;
    let state = directory.identity()?;
    if state.st_uid != uid || state.st_mode & 0o777 != 0o700 {
        return Err(Error::local(
            "Unsafe directory for local session synchronization",
        ));
    }
    let name = format!("{}.lock", local::hash(origin.as_bytes()));
    let file = directory.open_lock(&name)?;
    let stat = fs::fstat(&file).map_err(|_| unavailable())?;
    if stat.st_uid != uid || stat.st_mode & 0o777 != 0o600 {
        return Err(Error::local(
            "Unsafe lock for local session synchronization",
        ));
    }
    loop {
        let wait = remaining(deadline, stopped)?;
        match fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(file),
            Err(Errno::AGAIN | Errno::INTR) => thread::sleep(wait.min(PAUSE)),
            Err(_) => return Err(unavailable()),
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use crate::local::JSON_LIMIT;
    use std::io::{ErrorKind, Read, Write};
    use std::os::fd::AsFd;
    use std::process::{Child, Command, Stdio};

    pub(crate) fn lookup(
        origin: &str,
        deadline: Deadline,
        stopped: &AtomicBool,
    ) -> Result<Option<Vec<u8>>> {
        let mut command = Command::new("secret-tool");
        command.args(["lookup", "service", SERVICE, "origin", origin]);
        run(&mut command, None, deadline, stopped)
    }

    pub(crate) fn save(
        origin: &str,
        bytes: &[u8],
        deadline: Deadline,
        stopped: &AtomicBool,
    ) -> Result<()> {
        let mut command = Command::new("secret-tool");
        command.args([
            "store",
            "--label=Enumeray account",
            "service",
            SERVICE,
            "origin",
            origin,
        ]);
        run(&mut command, Some(bytes), deadline, stopped)?.ok_or_else(unavailable)?;
        Ok(())
    }

    pub(crate) fn clear(origin: &str, deadline: Deadline, stopped: &AtomicBool) -> Result<()> {
        let mut command = Command::new("secret-tool");
        command.args(["clear", "service", SERVICE, "origin", origin]);
        run(&mut command, None, deadline, stopped)?.ok_or_else(unavailable)?;
        Ok(())
    }

    fn run(
        command: &mut Command,
        input: Option<&[u8]>,
        deadline: Deadline,
        stopped: &AtomicBool,
    ) -> Result<Option<Vec<u8>>> {
        remaining(deadline, stopped)?;
        let mut child = command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| unavailable())?;
        let result = exchange(&mut child, input.unwrap_or_default(), deadline, stopped);
        if result.is_err() && !child.try_wait().is_ok_and(|status| status.is_some()) {
            let _ = child.kill();
            if !child.try_wait().is_ok_and(|status| status.is_some()) {
                let _ = thread::Builder::new().spawn(move || child.wait());
            }
        }
        result
    }

    fn nonblocking(stream: impl AsFd) -> Result<()> {
        let flags = fs::fcntl_getfl(&stream).map_err(|_| unavailable())?;
        fs::fcntl_setfl(stream, flags | fs::OFlags::NONBLOCK).map_err(|_| unavailable())
    }

    fn drain(stream: &mut impl Read, buffer: &mut Vec<u8>) -> Result<bool> {
        let mut chunk = [0; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => return Ok(true),
                Ok(count) if buffer.len() + count <= JSON_LIMIT => {
                    buffer.extend_from_slice(&chunk[..count])
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                _ => return Err(unavailable()),
            }
        }
    }

    fn exchange(
        child: &mut Child,
        mut input: &[u8],
        deadline: Deadline,
        stopped: &AtomicBool,
    ) -> Result<Option<Vec<u8>>> {
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take().ok_or_else(unavailable)?;
        let mut stderr = child.stderr.take().ok_or_else(unavailable)?;
        if let Some(stream) = &stdin {
            nonblocking(stream)?;
        }
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        let mut output = Vec::new();
        let mut errors = Vec::new();
        loop {
            let wait = remaining(deadline, stopped)?;
            if let Some(stream) = &mut stdin {
                match stream.write(input) {
                    Ok(count) => input = &input[count..],
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::WouldBlock | ErrorKind::Interrupted
                        ) => {}
                    Err(_) => return Err(unavailable()),
                }
                if input.is_empty() {
                    stdin = None;
                }
            }
            let output_closed = drain(&mut stdout, &mut output)?;
            let errors_closed = drain(&mut stderr, &mut errors)?;
            if output_closed
                && errors_closed
                && let Some(status) = child.try_wait().map_err(|_| unavailable())?
            {
                return if status.success() && input.is_empty() {
                    Ok(Some(output))
                } else if status.code() == Some(1) && errors.is_empty() && output.is_empty() {
                    Ok(None)
                } else {
                    Err(unavailable())
                };
            }
            thread::sleep(wait.min(PAUSE));
        }
    }

    #[test]
    fn credential_lookup_returns_when_a_helper_exceeds_its_budget() {
        let mut blocked = Command::new("/bin/sleep");
        blocked.arg("60");
        let start = std::time::Instant::now();
        let result = run(
            &mut blocked,
            None,
            Deadline::Monotonic(std::time::Instant::now() + Duration::from_millis(50)),
            &AtomicBool::new(false),
        );
        assert!(result.is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use security_framework::os::macos::keychain::SecKeychain;
    use security_framework::passwords;
    use std::sync::mpsc;

    const ITEM_NOT_FOUND: i32 = -25300;

    pub(crate) fn lookup(
        origin: &str,
        deadline: Deadline,
        stopped: &AtomicBool,
    ) -> Result<Option<Vec<u8>>> {
        let origin = origin.to_owned();
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .spawn(move || {
                let result = SecKeychain::default()
                    .and_then(|_| passwords::get_generic_password(SERVICE, &origin));
                let _ = sender.send(result);
            })
            .map_err(|_| unavailable())?;
        loop {
            match receiver.recv_timeout(remaining(deadline, stopped)?.min(PAUSE)) {
                Ok(Ok(bytes)) => return Ok(Some(bytes)),
                Ok(Err(error)) if error.code() == ITEM_NOT_FOUND => return Ok(None),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                _ => return Err(unavailable()),
            }
        }
    }

    pub(crate) fn save(
        origin: &str,
        bytes: &[u8],
        _deadline: Deadline,
        _stopped: &AtomicBool,
    ) -> Result<()> {
        passwords::set_generic_password(SERVICE, origin, bytes).map_err(|_| unavailable())
    }

    pub(crate) fn clear(origin: &str, _deadline: Deadline, _stopped: &AtomicBool) -> Result<()> {
        passwords::delete_generic_password(SERVICE, origin).map_err(|_| unavailable())
    }
}

pub(crate) use platform::{clear, lookup, save};
