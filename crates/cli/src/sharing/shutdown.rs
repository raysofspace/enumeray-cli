use crate::{Error, Result};
use signal_hook::SigId;
use signal_hook::consts::{SIGINT, SIGTERM};
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

pub(super) struct Shutdown {
    pub(super) interrupted: Arc<AtomicBool>,
    serving: Arc<Mutex<bool>>,
    interrupt_seen: Arc<AtomicBool>,
    drain: Arc<AtomicBool>,
    handlers: Vec<SigId>,
}

impl Shutdown {
    pub(super) fn new(drain_on_stop: bool) -> Result<Self> {
        let mut shutdown = Self {
            interrupted: Arc::new(AtomicBool::new(false)),
            serving: Arc::new(Mutex::new(false)),
            interrupt_seen: Arc::new(AtomicBool::new(false)),
            drain: Arc::new(AtomicBool::new(false)),
            handlers: Vec::new(),
        };
        shutdown.handlers.push(signal_hook::flag::register(
            SIGTERM,
            Arc::clone(&shutdown.interrupted),
        )?);
        if drain_on_stop {
            let (mut reader, writer) = UnixStream::pair()?;
            shutdown.handlers.push(signal_hook::flag::register(
                SIGINT,
                Arc::clone(&shutdown.interrupt_seen),
            )?);
            shutdown
                .handlers
                .push(signal_hook::low_level::pipe::register(SIGINT, writer)?);
            if shutdown.interrupt_seen.load(Ordering::SeqCst) {
                shutdown.interrupted.store(true, Ordering::Release);
            }
            let serving = Arc::clone(&shutdown.serving);
            let drain = Arc::clone(&shutdown.drain);
            let interrupted = Arc::clone(&shutdown.interrupted);
            // Count pipe bytes in normal thread context. The handler sets
            // the atomic flag before writing, even if the relay is delayed.
            thread::Builder::new().spawn(move || {
                while reader.read_exact(&mut [0]).is_ok() {
                    let before_serving = serving.lock().is_ok_and(|ready| !*ready);
                    if before_serving || drain.swap(true, Ordering::AcqRel) {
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
        let mut serving = self
            .serving
            .lock()
            .map_err(|_| Error::local("Could not establish the worker shutdown phase"))?;
        if !*serving {
            // The flag read is the boundary. The relay cannot classify any
            // signal after it until the serving phase is set.
            if self.interrupt_seen.load(Ordering::SeqCst) {
                self.interrupted.store(true, Ordering::Release);
            }
            *serving = true;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_serving_interrupt_detaches_even_if_the_pipe_relay_has_not_read_it() {
        let shutdown = Shutdown {
            interrupted: Arc::new(AtomicBool::new(false)),
            serving: Arc::new(Mutex::new(false)),
            interrupt_seen: Arc::new(AtomicBool::new(true)),
            drain: Arc::new(AtomicBool::new(false)),
            handlers: Vec::new(),
        };
        assert_eq!(shutdown.serving().unwrap_err().status, 130);
        assert!(shutdown.interrupted());
        assert!(!shutdown.draining());
    }
}
