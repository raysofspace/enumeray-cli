use crate::{Error, Result};
use signal_hook::SigId;
use signal_hook::consts::{SIGINT, SIGTERM};
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

pub(super) struct Shutdown {
    pub(super) interrupted: Arc<AtomicBool>,
    serving: Arc<AtomicBool>,
    drain: Arc<AtomicBool>,
    handlers: Vec<SigId>,
}

impl Shutdown {
    pub(super) fn new(drain_on_stop: bool) -> Result<Self> {
        let mut shutdown = Self {
            interrupted: Arc::new(AtomicBool::new(false)),
            serving: Arc::new(AtomicBool::new(false)),
            drain: Arc::new(AtomicBool::new(false)),
            handlers: Vec::new(),
        };
        shutdown.handlers.push(signal_hook::flag::register(
            SIGTERM,
            Arc::clone(&shutdown.interrupted),
        )?);
        if drain_on_stop {
            let (mut reader, writer) = UnixStream::pair()?;
            shutdown
                .handlers
                .push(signal_hook::low_level::pipe::register(SIGINT, writer)?);
            let serving = Arc::clone(&shutdown.serving);
            let drain = Arc::clone(&shutdown.drain);
            let interrupted = Arc::clone(&shutdown.interrupted);
            // The signal handler only writes a byte. Count interrupts in normal
            // thread context so two closely spaced deliveries still detach.
            thread::Builder::new().spawn(move || {
                while reader.read_exact(&mut [0]).is_ok() {
                    if !serving.load(Ordering::Acquire) || drain.swap(true, Ordering::AcqRel) {
                        interrupted.store(true, Ordering::Release);
                    }
                }
            })?;
        } else {
            shutdown.handlers.push(signal_hook::flag::register(
                SIGINT,
                Arc::clone(&shutdown.interrupted),
            )?);
        }
        Ok(shutdown)
    }

    pub(super) fn serving(&self) -> Result<()> {
        self.serving.store(true, Ordering::Release);
        self.check()
    }

    pub(super) fn draining(&self) -> bool {
        self.drain.load(Ordering::Acquire)
    }

    pub(super) fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }

    pub(super) fn check(&self) -> Result<()> {
        if self.interrupted() {
            Err(Error::new(130, "interrupted", "Sharing stopped"))
        } else {
            Ok(())
        }
    }
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            signal_hook::low_level::unregister(handler);
        }
    }
}
