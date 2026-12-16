use super::wait_to_retry;
use crate::data_tree::directory_at;
use crate::local::Dir;
use crate::logging::{CAPTURE_BYTES, MARKER, RECORD_BYTES, Stream};
use crate::worker_session::Worker;
use crate::{Error, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::Method;
use rustix::fs::Mode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

const RECORDS: &str = "records";
const CHECKPOINT: &str = "capture.json";
const HEADER_BYTES: usize = 13;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Boundary {
    bytes: u64,
    next_offset: u64,
    sealed: bool,
}

pub(super) struct Capture {
    directory: Dir,
    file: File,
    boundary: Boundary,
    remaining: usize,
    truncated: bool,
    failed: bool,
}

impl Capture {
    pub(super) fn open(directory: Dir) -> Result<Self> {
        let file = directory.create_file(RECORDS, Mode::RUSR | Mode::WUSR)?;
        let capture = Self {
            directory,
            file,
            boundary: Boundary::default(),
            remaining: CAPTURE_BYTES - MARKER.len(),
            truncated: false,
            failed: false,
        };
        capture.checkpoint()?;
        Ok(capture)
    }

    fn checkpoint(&self) -> Result<()> {
        self.file.sync_data()?;
        self.directory.write_json(CHECKPOINT, &json!(self.boundary))
    }

    fn record(&mut self, tag: u8, data: &[u8]) -> Result<()> {
        let mut header = [0; HEADER_BYTES];
        header[..8].copy_from_slice(&self.boundary.next_offset.to_be_bytes());
        header[8] = tag;
        header[9..].copy_from_slice(&(data.len() as u32).to_be_bytes());
        self.file.write_all(&header)?;
        self.file.write_all(&digest(&header, data))?;
        self.file.write_all(data)?;
        self.boundary.bytes += (HEADER_BYTES + 32 + data.len()) as u64;
        self.boundary.next_offset += 1;
        Ok(())
    }

    fn append(&mut self, stream: Stream, data: &[u8]) -> Result<()> {
        let keep = self.remaining.min(data.len());
        if keep != 0 {
            self.record(u8::from(stream == Stream::Stderr), &data[..keep])?;
            self.remaining -= keep;
        }
        if keep < data.len() {
            self.record(2, MARKER)?;
            self.truncated = true;
        }
        self.checkpoint()
    }

    pub(super) fn seal(&mut self, streams_closed: bool) -> Result<()> {
        if streams_closed && !self.failed {
            self.boundary.sealed = true;
            self.checkpoint()?;
        }
        Ok(())
    }
}

pub(super) fn drain(
    mut pipe: impl Read,
    stream: Stream,
    capture: &Mutex<Capture>,
) -> io::Result<()> {
    let mut buffer = vec![0; RECORD_BYTES];
    loop {
        let length = match pipe.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        // Only local capture is serialized. Delivery cannot hold this lock.
        let mut capture = capture
            .lock()
            .map_err(|_| io::Error::other("Log capture failed"))?;
        if !capture.failed
            && !capture.truncated
            && capture.append(stream, &buffer[..length]).is_err()
        {
            capture.failed = true;
        }
    }
}

fn digest(header: &[u8], data: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(header);
    digest.update(data);
    digest.finalize().into()
}

fn capture_gap() -> Error {
    Error::new(
        1,
        "log_gap",
        "Local log capture has no complete durable history",
    )
}

struct Spool {
    file: File,
    next: u64,
    bytes: u64,
    truncated: Option<u64>,
}

impl Spool {
    fn next_record(&mut self, boundary: Boundary) -> Result<Option<Value>> {
        if self.next >= boundary.next_offset {
            return if self.next == boundary.next_offset && self.bytes == boundary.bytes {
                Ok(None)
            } else {
                Err(capture_gap())
            };
        }
        let mut header = [0; HEADER_BYTES];
        let mut hash = [0; 32];
        self.file
            .read_exact(&mut header)
            .map_err(|_| capture_gap())?;
        self.file.read_exact(&mut hash).map_err(|_| capture_gap())?;
        let offset = u64::from_be_bytes(header[..8].try_into().expect("offset field"));
        let tag = header[8];
        let length = u32::from_be_bytes(header[9..].try_into().expect("length field")) as usize;
        let end = self.bytes + (HEADER_BYTES + hash.len() + length) as u64;
        if offset != self.next
            || tag > 2
            || length == 0
            || length > RECORD_BYTES
            || end > boundary.bytes
            || self.truncated.is_some()
        {
            return Err(capture_gap());
        }
        let mut data = vec![0; length];
        self.file.read_exact(&mut data).map_err(|_| capture_gap())?;
        if hash != digest(&header, &data) || (tag == 2 && data != MARKER) {
            return Err(capture_gap());
        }
        if tag == 2 {
            self.truncated = Some(offset);
        }
        self.next += 1;
        self.bytes = end;
        let stream = if tag == 0 {
            Stream::Stdout
        } else {
            Stream::Stderr
        };
        Ok(Some(
            json!({"offset": offset, "stream": stream, "data": STANDARD.encode(data)}),
        ))
    }
}

#[derive(Default)]
pub(super) struct Delivery {
    source_confirmed: AtomicBool,
    terminal: OnceLock<bool>,
    stopped: AtomicBool,
}

impl Delivery {
    pub(super) fn confirm_source(&self) {
        self.source_confirmed.store(true, Ordering::Release);
    }

    pub(super) fn terminal(&self, started: bool) {
        let _ = self.terminal.set(started);
    }

    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(super) fn publish(
        &self,
        worker: &Worker,
        job: &Dir,
        run: &str,
        already: u64,
        closed: bool,
    ) -> Result<bool> {
        if closed {
            return Ok(true);
        }
        while !self.source_confirmed.load(Ordering::Acquire) {
            if self.stopped() {
                return Ok(false);
            }
            worker.transfer_authority().check()?;
            thread::sleep(Duration::from_millis(40));
        }
        let path = format!("/worker/assignments/{run}/logs");
        let logs = loop {
            if self.stopped() {
                return Ok(false);
            }
            worker.transfer_authority().check()?;
            if job.stat("execution")?.is_some() {
                let logs = directory_at(job, "execution/logs")?;
                if logs.stat(CHECKPOINT)?.is_some() {
                    break logs;
                }
                if self.terminal.get() == Some(&true)
                    && logs.stat(RECORDS)?.is_none()
                    && logs.stat("stdout")?.is_some()
                    && logs.stat("stderr")?.is_some()
                {
                    return self.publish_legacy(worker, &path, already, &logs);
                }
            }
            match self.terminal.get() {
                Some(false) if already == 0 => {
                    return self.send(worker, &path, &json!({"items": [], "close": true}), 0, None);
                }
                Some(_) => return Err(capture_gap()),
                None => thread::sleep(Duration::from_millis(40)),
            }
        };
        let mut spool = Spool {
            file: logs.data_file(RECORDS)?,
            next: 0,
            bytes: 0,
            truncated: None,
        };
        loop {
            if self.stopped() {
                return Ok(false);
            }
            worker.transfer_authority().check()?;
            // Observe terminal authority first. Its capture boundary was sealed before the terminal report.
            let terminal = self.terminal.get().copied();
            let boundary: Boundary =
                serde_json::from_value(logs.live_json(CHECKPOINT)?).map_err(|_| capture_gap())?;
            if boundary.next_offset < already {
                return Err(capture_gap());
            }
            if let Some(record) = spool.next_record(boundary)? {
                if spool.next <= already {
                    continue;
                }
                // One record fixes batch identity independently of later capture progress and restarts.
                let mut batch = json!({"items": [record], "close": false});
                if spool.truncated == Some(spool.next - 1) {
                    batch["truncated_at"] = json!(spool.truncated);
                }
                if !self.send(worker, &path, &batch, spool.next, spool.truncated)? {
                    return Ok(false);
                }
            } else if let Some(started) = terminal {
                if !boundary.sealed && (started || spool.next != 0) {
                    return Err(capture_gap());
                }
                return self.send(
                    worker,
                    &path,
                    &json!({"items": [], "close": true}),
                    spool.next,
                    spool.truncated,
                );
            } else {
                thread::sleep(Duration::from_millis(40));
            }
        }
    }

    fn send(
        &self,
        worker: &Worker,
        path: &str,
        batch: &Value,
        next: u64,
        truncated: Option<u64>,
    ) -> Result<bool> {
        let mut delay = Duration::from_millis(250);
        while !self.stopped() {
            let result = worker
                .transfer_request(Method::PUT, path)?
                .value(batch)?
                .json(&[200]);
            match result {
                Ok(reply) => {
                    if reply["next_offset"] != next
                        || reply["closed"] != batch["close"]
                        || reply.get("truncated_at") != Some(&json!(truncated))
                    {
                        return Err(Error::new(
                            1,
                            "log_conflict",
                            "The service acknowledged different log history",
                        ));
                    }
                    return Ok(true);
                }
                Err(error)
                    if error.retryable()
                        || error.http_status.is_some_and(|status| status >= 500) =>
                {
                    wait_to_retry(worker, &mut delay, &error, || self.stopped())?;
                }
                Err(error) if super::run_write_fenced(&error) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    fn publish_legacy(
        &self,
        worker: &Worker,
        path: &str,
        already: u64,
        logs: &Dir,
    ) -> Result<bool> {
        // Earlier v2 supervisors wrote one raw file per stream and assigned offsets at delivery.
        // Recreate that order only for an intact, terminal capture in the previous format.
        let mut files = Vec::with_capacity(2);
        let mut remaining = (CAPTURE_BYTES - MARKER.len()) as u64;
        let mut overflowing = false;
        let mut records = 0;
        for stream in [Stream::Stdout, Stream::Stderr] {
            let file = logs.data_file(stream.name()).map_err(|_| capture_gap())?;
            let length = file.metadata()?.len();
            let retained = length.min(remaining);
            overflowing |= retained < length;
            remaining -= retained;
            records += retained.div_ceil(RECORD_BYTES as u64);
            files.push((stream, file, retained));
        }
        let marker = overflowing.then_some(records);
        if already > records + u64::from(overflowing) {
            return Err(capture_gap());
        }
        let acknowledged_marker = marker.filter(|offset| *offset < already);
        let mut next = 0;
        let mut buffer = vec![0; RECORD_BYTES];
        for (stream, mut file, mut retained) in files {
            while retained > 0 {
                let size = retained.min(RECORD_BYTES as u64) as usize;
                file.read_exact(&mut buffer[..size])
                    .map_err(|_| capture_gap())?;
                retained -= size as u64;
                let item = json!({"offset": next, "stream": stream, "data": STANDARD.encode(&buffer[..size])});
                next += 1;
                if !self.send(
                    worker,
                    path,
                    &json!({"items": [item], "close": false}),
                    next.max(already),
                    acknowledged_marker,
                )? {
                    return Ok(false);
                }
            }
        }
        if let Some(offset) = marker {
            let item = json!({"offset": offset, "stream": Stream::Stderr, "data": STANDARD.encode(MARKER)});
            let batch = json!({"items": [item], "close": false, "truncated_at": offset});
            next += 1;
            if !self.send(worker, path, &batch, next, marker)? {
                return Ok(false);
            }
        }
        self.send(
            worker,
            path,
            &json!({"items": [], "close": true}),
            next,
            marker,
        )
    }
}
