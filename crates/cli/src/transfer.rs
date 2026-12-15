use crate::local::{self, Dir, required_number, required_string};
use crate::net::{BulkResponse, Request, check_interrupt, collection_remaining};
use crate::worker_session::TransferAuthority;
use crate::{Error, Result};
use bytes::Bytes;
use reqwest::{Method, header::HeaderMap};
use rustix::fs::{self, Mode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

const PART_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 10_000 * PART_BYTES;
const PRIVATE: Mode = Mode::from_bits_truncate(0o600);

type Requests<'a> = dyn Fn(Method, &str) -> Result<Request> + 'a;

#[derive(Clone, Copy, Default)]
pub(crate) struct Retry<'a> {
    deadline: Option<Instant>,
    authority: Option<&'a TransferAuthority>,
    stopped: Option<&'a AtomicBool>,
}

impl<'a> Retry<'a> {
    pub(crate) fn collection(deadline: Option<Instant>) -> Self {
        Self {
            deadline,
            authority: None,
            stopped: None,
        }
    }

    pub(crate) fn worker(authority: &'a TransferAuthority) -> Self {
        Self {
            deadline: None,
            authority: Some(authority),
            stopped: None,
        }
    }

    pub(crate) fn interruptible(stopped: &'a AtomicBool) -> Self {
        Self {
            stopped: Some(stopped),
            ..Self::default()
        }
    }

    pub(crate) fn check(self) -> Result<Option<Duration>> {
        if let Some(stopped) = self.stopped {
            check_interrupt(stopped, "Result recovery stopped")?;
        }
        if let Some(authority) = self.authority {
            authority.check()?;
        }
        self.deadline.map(collection_remaining).transpose()
    }

    pub(crate) fn pause(self, delay: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            let budget = self.check()?;
            let left = delay.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Ok(());
            }
            let left = budget.map_or(left, |budget| left.min(budget));
            thread::sleep(if self.authority.is_some() || self.stopped.is_some() {
                left.min(TransferAuthority::POLL_INTERVAL)
            } else {
                left
            });
        }
    }

    pub(crate) fn run<T>(self, operation: impl FnMut() -> Result<T>) -> Result<T> {
        self.run_if(operation, |_| true)
    }

    pub(crate) fn run_if<T>(
        self,
        mut operation: impl FnMut() -> Result<T>,
        should_retry: impl Fn(&Error) -> bool,
    ) -> Result<T> {
        let mut failures = 0;
        loop {
            self.check()?;
            match operation() {
                Err(error) if error.retryable() && should_retry(&error) => {
                    self.after_failure(&mut failures, error)?;
                }
                outcome => return outcome,
            }
        }
    }

    fn after_failure(self, failures: &mut u32, error: Error) -> Result<()> {
        *failures += 1;
        if *failures >= 5 {
            self.check()?;
            return Err(error);
        }
        let ceiling = 250 * (1 << (*failures - 1));
        let jitter = Uuid::new_v4().as_u128() % (ceiling + 1);
        let delay = Duration::from_millis(jitter as u64).max(error.retry_after.unwrap_or_default());
        self.pause(delay)
    }
}

struct UploadRequests<'a> {
    request: &'a Requests<'a>,
    retry: Retry<'a>,
}

impl UploadRequests<'_> {
    fn send(&self, method: Method, path: &str) -> Result<Request> {
        self.retry.check()?;
        (self.request)(method, path)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct UploadIdentity {
    upload_id: String,
    blob_id: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Part {
    part: u32,
    size: u64,
    sha256: String,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum UploadState {
    Open,
    Verifying,
    Verified,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    upload_id: String,
    blob_id: String,
    size: u64,
    sha256: String,
    part_size: u64,
    parts: Vec<Part>,
    state: UploadState,
    expires_at: String,
}

impl Progress {
    fn identity(&self) -> UploadIdentity {
        UploadIdentity {
            upload_id: self.upload_id.clone(),
            blob_id: self.blob_id.clone(),
        }
    }

    fn validate(&self, size: u64, digest: &str, identity: Option<&UploadIdentity>) -> Result<()> {
        let count = size.div_ceil(PART_BYTES);
        if self.size != size
            || self.sha256 != digest
            || self.part_size != PART_BYTES
            || !local::uuid(&self.upload_id)
            || !local::uuid(&self.blob_id)
            || identity.is_some_and(|identity| {
                self.upload_id != identity.upload_id || self.blob_id != identity.blob_id
            })
            || time::OffsetDateTime::parse(
                &self.expires_at,
                &time::format_description::well_known::Rfc3339,
            )
            .is_err()
            || (self.state != UploadState::Open && self.parts.len() as u64 != count)
            || self
                .parts
                .windows(2)
                .any(|pair| pair[0].part >= pair[1].part)
            || self.parts.iter().any(|receipt| {
                let part = u64::from(receipt.part);
                part == 0
                    || part > count
                    || receipt.size != (size - (part - 1) * PART_BYTES).min(PART_BYTES)
                    || !valid_digest(&receipt.sha256)
            })
        {
            return Err(Error::corruption());
        }
        Ok(())
    }

    fn acknowledged(&self, expected: &Part) -> Result<bool> {
        match self
            .parts
            .binary_search_by_key(&expected.part, |part| part.part)
        {
            Ok(index) if self.parts[index] == *expected => Ok(true),
            Ok(_) => Err(Error::corruption()),
            Err(_) => Ok(false),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UploadJournal {
    reservation: Value,
    key: String,
    restore_blob_id: Option<String>,
    identity: Option<UploadIdentity>,
}

impl UploadJournal {
    fn begin_restore(&mut self, identity: &UploadIdentity) {
        self.key = local::unique();
        self.restore_blob_id = Some(identity.blob_id.clone());
        self.identity = None;
    }
}

pub(crate) struct UploadedBlob {
    pub id: String,
    pub restored: bool,
}

pub(crate) fn upload(
    request: impl Fn(Method, &str) -> Result<Request>,
    key: &str,
    reservation: &Value,
    mut source: File,
    journal_dir: &Dir,
    expected_blob: Option<&str>,
    retry: Retry<'_>,
) -> Result<UploadedBlob> {
    retry.check()?;
    let request = UploadRequests {
        request: &request,
        retry,
    };
    let size = required_number(reservation, "size")?;
    let digest = required_string(reservation, "sha256")?;
    if !local::uuid(key) || size > MAX_FILE_BYTES || !valid_digest(digest) {
        return Err(Error::corruption());
    }
    if expected_blob.is_some() {
        let before = file_stat(&source)?;
        if source.metadata()?.len() != size
            || hash_exact(&mut source, size, retry)?.as_deref() != Some(digest)
            || !local::same_file(&before, &file_stat(&source)?)
        {
            return Err(Error::new(
                1,
                "integrity_error",
                "The prepared upload bytes do not match the saved fingerprint",
            ));
        }
        source.rewind()?;
    }
    let record = format!("transfer-{key}.json");
    let mut journal = if journal_dir.stat(&record)?.is_some() {
        read_as(journal_dir.json(&record)?)?
    } else {
        let journal = UploadJournal {
            reservation: reservation.clone(),
            key: key.to_owned(),
            restore_blob_id: None,
            identity: None,
        };
        journal_dir.write_json(&record, &json!(journal))?;
        journal
    };
    if journal.reservation != *reservation
        || !local::uuid(&journal.key)
        || journal
            .restore_blob_id
            .as_deref()
            .is_some_and(|id| !local::uuid(id))
        || expected_blob.is_some_and(|expected| {
            !local::uuid(expected)
                || journal
                    .restore_blob_id
                    .as_deref()
                    .is_some_and(|id| id != expected)
                || journal
                    .identity
                    .as_ref()
                    .is_some_and(|identity| identity.blob_id != expected)
        })
    {
        return Err(Error::corruption());
    }

    let previous_upload = journal
        .identity
        .as_ref()
        .map(|identity| identity.upload_id.clone());
    let initial = open_upload(
        &request,
        &mut journal,
        journal_dir,
        &record,
        size,
        digest,
        expected_blob,
    )?;
    let identity = initial.identity();
    let path = format!("/uploads/{}", identity.upload_id);
    let mut whole = Sha256::new();
    let mut confirmed = Vec::new();
    let receipts = format!("parts-{}.json", identity.upload_id);
    let mut offset = 0;
    for number in 1..=size.div_ceil(PART_BYTES) {
        retry.check()?;
        let part_size = (size - offset).min(PART_BYTES);
        let mut bytes = vec![0; part_size as usize];
        match source.read_exact(&mut bytes) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(Error::new(
                    1,
                    "integrity_error",
                    "The upload source is shorter than its recorded size",
                ));
            }
            result => result?,
        }
        whole.update(&bytes);
        let part = Part {
            part: number as u32,
            size: part_size,
            sha256: local::hash(&bytes),
        };
        if !initial.acknowledged(&part)? {
            let bytes = Bytes::from(bytes);
            let endpoint = format!("{path}/parts/{number}");
            let mut attempted = false;
            retry.run(|| {
                if attempted && inspect(&request, &identity, size, digest)?.acknowledged(&part)? {
                    return Ok(());
                }
                attempted = true;
                let acknowledged: Part = read_as(
                    request
                        .send(Method::PUT, &endpoint)?
                        .upload_part(bytes.clone(), &part.sha256)?,
                )?;
                if acknowledged != part {
                    return Err(Error::corruption());
                }
                Ok(())
            })?;
        }
        confirmed.push(part);
        let evidence = confirmed
            .iter()
            .enumerate()
            .map(|(index, part)| {
                json!({"part": part.part, "offset": index as u64 * PART_BYTES,
                "size": part.size, "sha256": part.sha256})
            })
            .collect::<Vec<_>>();
        journal_dir.write_json(&receipts, &json!(evidence))?;
        offset += part_size;
    }
    if source.read(&mut [0])? != 0 || local::encode_hex(&whole.finalize()) != digest {
        return Err(Error::corruption());
    }
    seal(&request, initial, &identity, &confirmed)?;
    Ok(UploadedBlob {
        restored: journal.restore_blob_id.is_some()
            && previous_upload.as_deref() != Some(identity.upload_id.as_str()),
        id: identity.blob_id,
    })
}

fn seal(
    request: &UploadRequests<'_>,
    initial: Progress,
    identity: &UploadIdentity,
    confirmed: &[Part],
) -> Result<()> {
    let (size, digest) = (initial.size, initial.sha256.clone());
    wait_for_verification(
        &identity.upload_id,
        initial,
        confirmed,
        request.retry,
        |method, path| {
            if method == Method::GET {
                return inspect(request, identity, size, &digest);
            }
            let current: Progress =
                read_as(request.send(method, path)?.transfer_json(&[200, 202])?)?;
            current.validate(size, &digest, Some(identity))?;
            Ok(current)
        },
    )
}

fn wait_for_verification(
    upload_id: &str,
    initial: Progress,
    confirmed: &[Part],
    retry: Retry<'_>,
    mut request: impl FnMut(Method, &str) -> Result<Progress>,
) -> Result<()> {
    let inspect = format!("/uploads/{upload_id}");
    let complete = format!("{inspect}/complete");
    let mut failures = 0;
    let mut completion_uncertain = false;
    // The initial observation predates any missing parts sent by this upload.
    // Only the receipts from fresh observations must match the completed set.
    let mut state = initial.state;
    let mut observe = |method, path: &str| {
        let progress = request(method, path)?;
        if progress.parts != confirmed {
            return Err(Error::corruption());
        }
        Ok(progress.state)
    };
    loop {
        match state {
            UploadState::Verified => return Ok(()),
            UploadState::Verifying => {
                retry.pause(Duration::from_millis(250))?;
                state = retry.run(|| observe(Method::GET, &inspect))?;
                if state == UploadState::Open && !completion_uncertain {
                    // The exact receipt set is still sealed. This verifier ended
                    // without a digest verdict, so retry completion on the same upload.
                    let mut error = Error::new(
                        1,
                        "unavailable",
                        "Upload verification stopped. Retry completion on the saved upload.",
                    );
                    error.retryable = true;
                    retry.after_failure(&mut failures, error)?;
                }
                continue;
            }
            UploadState::Open => {}
        }
        retry.check()?;
        match observe(Method::POST, &complete) {
            Ok(current) if current != UploadState::Open => {
                state = current;
                completion_uncertain = false;
            }
            Ok(_) => return Err(Error::corruption()),
            Err(error) if error.retryable() => {
                retry.after_failure(&mut failures, error)?;
                // The exact same POST might already have started a verifier.
                // Inspect before replaying and count this attempt only once.
                state = retry.run(|| observe(Method::GET, &inspect))?;
                completion_uncertain = true;
            }
            Err(error) => return Err(error),
        }
    }
}

fn open_upload(
    request: &UploadRequests<'_>,
    journal: &mut UploadJournal,
    directory: &Dir,
    record: &str,
    size: u64,
    digest: &str,
    expected_blob: Option<&str>,
) -> Result<Progress> {
    if let Some(identity) = journal.identity.clone() {
        match request
            .retry
            .run(|| inspect(request, &identity, size, digest))
        {
            Err(error) if matches!(error.code.as_str(), "upload_expired" | "digest_mismatch") => {
                journal.begin_restore(&identity);
                directory.write_json(record, &json!(journal))?;
            }
            outcome => return outcome,
        }
    }
    let mut reservation = journal.reservation.clone();
    if let Some(blob) = &journal.restore_blob_id {
        reservation["restore_blob_id"] = json!(blob);
    }
    let reserve = |key: &str, body: &Value| {
        request.retry.run(|| {
            request
                .send(Method::POST, "/uploads")?
                .key(key)
                .value(body)?
                .transfer_json(&[201])
        })
    };
    let reserved: Progress = read_as(match reserve(&journal.key, &reservation) {
        Err(error) if error.code == "key_expired" => {
            journal.key = local::unique();
            if let Some(expected) = expected_blob {
                journal.restore_blob_id = Some(expected.to_owned());
                reservation["restore_blob_id"] = json!(expected);
            }
            directory.write_json(record, &json!(journal))?;
            reserve(&journal.key, &reservation)?
        }
        outcome => outcome?,
    })?;
    reserved.validate(size, digest, None)?;
    if expected_blob.is_some_and(|id| reserved.blob_id != id)
        || journal
            .restore_blob_id
            .as_ref()
            .is_some_and(|id| reserved.blob_id != *id)
    {
        return Err(Error::corruption());
    }
    let identity = reserved.identity();
    journal.identity = Some(identity.clone());
    directory.write_json(record, &json!(journal))?;
    // The creation reply is replayed verbatim even after newer parts commit.
    request
        .retry
        .run(|| inspect(request, &identity, size, digest))
}

fn inspect(
    request: &UploadRequests<'_>,
    identity: &UploadIdentity,
    size: u64,
    digest: &str,
) -> Result<Progress> {
    if !local::uuid(&identity.upload_id) || !local::uuid(&identity.blob_id) {
        return Err(Error::corruption());
    }
    let progress: Progress = read_as(
        request
            .send(Method::GET, &format!("/uploads/{}", identity.upload_id))?
            .transfer_json(&[200])?,
    )?;
    progress.validate(size, digest, Some(identity))?;
    Ok(progress)
}

pub(crate) struct Blob<'a> {
    pub id: &'a str,
    pub size: u64,
    pub digest: &'a str,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DownloadJournal {
    blob_id: String,
    size: u64,
    digest: String,
    root: (u64, u64),
    destination: std::path::PathBuf,
    temporary: String,
    identity: (u64, u64),
    ranges: Vec<Option<String>>,
}

impl DownloadJournal {
    fn saved(
        records: &Dir,
        scope: &Dir,
        record: &str,
        blob: &Blob<'_>,
        target: &std::path::Path,
    ) -> Result<Option<Self>> {
        if records.stat(record)?.is_none() {
            return Ok(None);
        }
        let journal: Self = read_as(records.json(record)?)?;
        if journal.blob_id != blob.id
            || journal.size != blob.size
            || journal.digest != blob.digest
            || journal.root != identity(&scope.identity()?)
            || journal.destination != target
            || journal.ranges.len() as u64 != blob.size.div_ceil(PART_BYTES).max(1)
            || !local::uuid(&journal.temporary)
        {
            return Err(Error::corruption());
        }
        Ok(Some(journal))
    }

    fn open(
        location: &DownloadLocation<'_>,
        record: &str,
        blob: &Blob<'_>,
        target: std::path::PathBuf,
    ) -> Result<(Self, File)> {
        let scratch = location.scratch;
        let root = identity(&location.scope.identity()?);
        let count = blob.size.div_ceil(PART_BYTES).max(1);
        let saved = Self::saved(location.records, location.scope, record, blob, &target)?;
        let journal = if let Some(journal) = saved
            && scratch.stat(&journal.temporary)?.is_some()
        {
            journal
        } else {
            let temporary = local::unique();
            let created = scratch.create_file(&temporary, PRIVATE)?;
            fs::fchmod(&created, PRIVATE)
                .map_err(|_| Error::local("Could not secure the temporary download"))?;
            created.sync_all()?;
            scratch.sync()?;
            let journal = Self {
                blob_id: blob.id.to_owned(),
                size: blob.size,
                digest: blob.digest.to_owned(),
                root,
                destination: target,
                identity: identity(&file_stat(&created)?),
                temporary,
                ranges: vec![None; count as usize],
            };
            location.records.write_json(record, &json!(journal))?;
            journal
        };
        let pending = scratch.update_file(&journal.temporary)?;
        let opened = file_stat(&pending)?;
        if identity(&opened) != journal.identity || opened.st_mode & 0o7777 != 0o600 {
            return Err(Error::corruption());
        }
        Ok((journal, pending))
    }

    fn recheck_ranges(&mut self, pending: &mut File, retry: Retry<'_>) -> Result<bool> {
        if pending.metadata()?.len() > self.size {
            pending.set_len(self.size)?;
            pending.sync_all()?;
        }
        let mut invalidated = false;
        for (index, saved) in self.ranges.iter_mut().enumerate() {
            if let Some(digest) = saved {
                let (start, length) = span(self.size, index);
                pending.seek(SeekFrom::Start(start))?;
                if hash_exact(pending, length, retry)?.as_ref() != Some(digest) {
                    *saved = None;
                    invalidated = true;
                }
            }
        }
        Ok(invalidated)
    }
}

pub(crate) fn download(
    request: impl Fn(Method, &str) -> Result<Request>,
    scratch: &Dir,
    blob: Blob<'_>,
    destination: &Dir,
    name: &str,
    retry: Retry<'_>,
    recheck_parent: impl Fn() -> Result<()>,
) -> Result<()> {
    let target = destination.path.join(name);
    let scope = scratch
        .path
        .parent()
        .filter(|root| target.starts_with(root))
        .ok_or_else(Error::corruption)?;
    let scope = Dir::open(scope, false)?;
    download_at(
        request,
        DownloadLocation {
            scope: &scope,
            scratch,
            scratch_parent: &scope,
            records: scratch,
        },
        blob,
        destination,
        name,
        retry,
        recheck_parent,
    )
}

/// Transfer records can live on a different filesystem from staging bytes.
/// The staging directory and intended destination must share a mount.
#[derive(Clone, Copy)]
pub(crate) struct DownloadLocation<'a> {
    pub(crate) scope: &'a Dir,
    pub(crate) scratch: &'a Dir,
    pub(crate) scratch_parent: &'a Dir,
    pub(crate) records: &'a Dir,
}

impl DownloadLocation<'_> {
    fn check(&self, destination: &Dir) -> Result<()> {
        let name = self
            .scratch
            .path
            .file_name()
            .ok_or_else(Error::corruption)?;
        if !destination.path.starts_with(&self.scope.path)
            || !self.scratch.is_bound_to(self.scratch_parent, name)?
            || !self.scratch.same_mount_as(destination)?
        {
            return Err(Error::corruption());
        }
        Ok(())
    }
}

pub(crate) fn download_at(
    request: impl Fn(Method, &str) -> Result<Request>,
    location: DownloadLocation<'_>,
    blob: Blob<'_>,
    destination: &Dir,
    name: &str,
    retry: Retry<'_>,
    recheck_parent: impl Fn() -> Result<()>,
) -> Result<()> {
    retry.check()?;
    local::portable(name)?;
    if name.contains('/')
        || !local::uuid(blob.id)
        || blob.size > MAX_FILE_BYTES
        || !valid_digest(blob.digest)
    {
        return Err(Error::corruption());
    }
    recheck_parent()?;
    location.check(destination)?;
    let scratch = location.scratch;
    let records = location.records;
    let record = format!("{}.json", blob.id);
    let target = destination.path.join(name);
    if destination.stat(name)?.is_some() {
        if !matches_local(destination, name, &blob, retry)? {
            return Err(file_conflict());
        }
        recheck_parent()?;
        destination.sync()?;
        if let Some(journal) =
            DownloadJournal::saved(records, location.scope, &record, &blob, &target)?
            && scratch.stat(&journal.temporary)?.is_none()
        {
            // The final rename can survive an interruption before journal removal.
            records.remove_file(&record)?;
            records.sync()?;
        }
        return Ok(());
    }
    let (mut journal, mut pending) = DownloadJournal::open(&location, &record, &blob, target)?;
    if journal.recheck_ranges(&mut pending, retry)? {
        records.write_json(&record, &json!(journal))?;
    }

    for index in 0..journal.ranges.len() {
        if journal.ranges[index].is_some() {
            continue;
        }
        let (start, length) = span(blob.size, index);
        let digest = retry.run(|| {
            let mut get = request(Method::GET, &format!("/blobs/{}", blob.id))?;
            let range = (journal.ranges.len() > 1).then(|| (start, start + length - 1));
            if let Some((start, end)) = range {
                get = get.range(start, end);
            }
            if let Some(deadline) = retry.deadline {
                get = get.collection_until(deadline);
            }
            let response = get.download()?;
            let content_range =
                range.map(|(start, end)| format!("bytes {start}-{end}/{}", blob.size));
            verify_headers(&response, length, blob.digest, content_range.as_deref())?;
            pending.seek(SeekFrom::Start(start))?;
            fetch(response, &mut pending, length, retry)
        })?;
        pending.sync_all()?;
        journal.ranges[index] = Some(digest);
        records.write_json(&record, &json!(journal))?;
    }

    let verified = file_stat(&pending)?;
    pending.rewind()?;
    let actual = hash_exact(&mut pending, blob.size, retry)?;
    if !local::same_file(&verified, &file_stat(&pending)?)
        || !scratch
            .stat(&journal.temporary)?
            .is_some_and(|visible| local::same_file(&visible, &verified))
    {
        return Err(Error::corruption());
    }
    if pending.metadata()?.len() != blob.size || actual.as_deref() != Some(blob.digest) {
        // Checkpoint hashes establish local continuity. The full digest is authoritative.
        scratch.remove_file(&journal.temporary)?;
        records.remove_file(&record)?;
        records.sync()?;
        scratch.sync()?;
        return Err(Error::corruption());
    }
    retry.check()?;
    recheck_parent()?;
    location.check(destination)?;
    if !scratch.install_exclusive(&journal.temporary, destination, name)? {
        if !matches_local(destination, name, &blob, retry)? {
            return Err(file_conflict());
        }
        recheck_parent()?;
        destination.sync()?;
        if scratch
            .stat(&journal.temporary)?
            .is_some_and(|visible| local::same_file(&visible, &verified))
        {
            scratch.remove_file(&journal.temporary)?;
        }
    }
    records.remove_file(&record)?;
    scratch.sync()?;
    records.sync()
}

fn span(size: u64, index: usize) -> (u64, u64) {
    let start = index as u64 * PART_BYTES;
    (start, (size - start).min(PART_BYTES))
}

fn verify_headers(
    response: &BulkResponse,
    length: u64,
    digest: &str,
    range: Option<&str>,
) -> Result<()> {
    let headers = response.headers();
    let expected_status = if range.is_some() { 206 } else { 200 };
    if response.status().as_u16() != expected_status
        || header(headers, "content-range")? != range
        || header(headers, "content-type")? != Some("application/octet-stream")
        || header(headers, "accept-ranges")? != Some("bytes")
        || header(headers, "x-blob-sha256")? != Some(digest)
        || header(headers, "content-length")?.and_then(|n| n.parse::<u64>().ok()) != Some(length)
    {
        return Err(Error::corruption());
    }
    Ok(())
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|value| value.to_str().map_err(|_| Error::corruption()))
        .transpose()?;
    if values.next().is_some() {
        return Err(Error::corruption());
    }
    Ok(value)
}

fn fetch(
    mut response: BulkResponse,
    target: &mut File,
    length: u64,
    retry: Retry<'_>,
) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut unread = length;
    while unread > 0 {
        retry.check()?;
        let step = (buffer.len() as u64).min(unread) as usize;
        let read = response.read_into(&mut buffer[..step])?;
        if read == 0 {
            return Err(Error::network());
        }
        target.write_all(&buffer[..read])?;
        hash.update(&buffer[..read]);
        unread -= read as u64;
    }
    retry.check()?;
    if response.read_into(&mut [0])? != 0 {
        return Err(Error::corruption());
    }
    Ok(local::encode_hex(&hash.finalize()))
}

pub(crate) fn check_local(root: &Dir, name: &str, blob: &Blob<'_>) -> Result<bool> {
    check_local_until(root, name, blob, None)
}

pub(crate) fn check_local_until(
    root: &Dir,
    name: &str,
    blob: &Blob<'_>,
    deadline: Option<Instant>,
) -> Result<bool> {
    matches_local(root, name, blob, Retry::collection(deadline))
}

pub(crate) fn matches_local(
    root: &Dir,
    name: &str,
    blob: &Blob<'_>,
    retry: Retry<'_>,
) -> Result<bool> {
    retry.check()?;
    let file = root.data_file(name).map_err(|_| file_conflict())?;
    Ok(verified_fingerprint(root, name, file, blob.size, blob.digest, retry)?.is_some())
}

pub(crate) fn verified_fingerprint(
    root: &Dir,
    name: &str,
    mut file: File,
    size: u64,
    digest: &str,
    retry: Retry<'_>,
) -> Result<Option<fs::Stat>> {
    let before = file_stat(&file)?;
    if file.metadata()?.len() != size {
        return Ok(None);
    }
    let checksum = hash_exact(&mut file, size, retry)?;
    retry.check()?;
    let matches = checksum.as_deref() == Some(digest)
        && local::same_file(&before, &file_stat(&file)?)
        && root
            .stat(name)?
            .is_some_and(|current| local::same_file(&before, &current));
    Ok(matches.then_some(before))
}

fn hash_exact(source: &mut File, length: u64, retry: Retry<'_>) -> Result<Option<String>> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut unread = length;
    while unread > 0 {
        retry.check()?;
        let step = (buffer.len() as u64).min(unread) as usize;
        let read = source.read(&mut buffer[..step])?;
        if read == 0 {
            return Ok(None);
        }
        hash.update(&buffer[..read]);
        unread -= read as u64;
    }
    Ok(Some(local::encode_hex(&hash.finalize())))
}

fn identity(stat: &fs::Stat) -> (u64, u64) {
    #[allow(clippy::unnecessary_cast)]
    (stat.st_dev as u64, stat.st_ino as u64)
}

fn file_stat(file: &File) -> Result<fs::Stat> {
    fs::fstat(file).map_err(|error| {
        Error::local("Could not check the temporary file identity").with_local_io(&error.into())
    })
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && local::lower_hex(digest)
}

fn read_as<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|_| Error::corruption())
}

fn file_conflict() -> Error {
    Error::new(
        1,
        "file_conflict",
        "An existing output conflicts with the verified result",
    )
}

pub(crate) fn deadline_reached(error: &Error) -> bool {
    error.code == "collection_deadline"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    fn unavailable(delay: Duration) -> Error {
        let mut error = Error::network();
        error.retry_after = Some(delay);
        error
    }

    const UPLOAD: &str = "550e8400-e29b-41d4-a716-446655440000";

    fn sealed_part() -> Part {
        Part {
            part: 1,
            size: 7,
            sha256: local::hash(b"fixture"),
        }
    }

    fn verification_progress(state: UploadState) -> Progress {
        Progress {
            upload_id: UPLOAD.to_owned(),
            blob_id: "550e8400-e29b-41d4-a716-446655440001".to_owned(),
            size: 7,
            sha256: local::hash(b"fixture"),
            part_size: PART_BYTES,
            parts: vec![sealed_part()],
            state,
            expires_at: "2026-12-15T00:00:00Z".to_owned(),
        }
    }

    #[test]
    fn seals_newly_acknowledged_parts_after_the_initial_inspection() {
        let mut initial = verification_progress(UploadState::Open);
        initial.parts.clear();
        let part = sealed_part();
        let mut requests = 0;
        wait_for_verification(
            UPLOAD,
            initial,
            &[part],
            Retry::default(),
            |method, path| {
                requests += 1;
                assert_eq!(method, Method::POST);
                assert_eq!(path, format!("/uploads/{UPLOAD}/complete"));
                Ok(verification_progress(UploadState::Verified))
            },
        )
        .unwrap();
        assert_eq!(requests, 1);
    }

    #[test]
    fn five_detached_verifier_failures_stop_the_same_complete_operation() {
        let mut completes = 0;
        let mut polls = 0u32;
        let error = wait_for_verification(
            UPLOAD,
            verification_progress(UploadState::Open),
            &[sealed_part()],
            Retry::default(),
            |method, path| {
                if method == Method::POST {
                    assert_eq!(path, format!("/uploads/{UPLOAD}/complete"));
                    completes += 1;
                    assert!(completes <= 5);
                    return Ok(verification_progress(UploadState::Verifying));
                }
                assert_eq!(method, Method::GET);
                assert_eq!(path, format!("/uploads/{UPLOAD}"));
                polls += 1;
                Ok(verification_progress(if polls.is_multiple_of(2) {
                    UploadState::Open
                } else {
                    UploadState::Verifying
                }))
            },
        )
        .unwrap_err();
        assert_eq!(error.code, "unavailable");
        assert!(error.retryable());
        assert_eq!(completes, 5);
        assert_eq!(polls, 10);
    }

    #[test]
    fn healthy_verifier_polls_interrupt_consecutive_observation_failures() {
        let mut healthy = 0;
        let mut failed = 0;
        wait_for_verification(
            UPLOAD,
            verification_progress(UploadState::Verifying),
            &[sealed_part()],
            Retry::default(),
            |method, path| {
                assert_eq!(method, Method::GET);
                assert_eq!(path, format!("/uploads/{UPLOAD}"));
                if healthy == failed {
                    failed += 1;
                    return Err(Error::network());
                }
                healthy += 1;
                Ok(verification_progress(if healthy == 7 {
                    UploadState::Verified
                } else {
                    UploadState::Verifying
                }))
            },
        )
        .unwrap();
        assert_eq!(failed, 7);
        assert_eq!(healthy, 7);
    }

    #[test]
    fn detached_and_lost_complete_replies_share_five_attempts() {
        let mut completes = 0;
        let mut polls = 0;
        let error = wait_for_verification(
            UPLOAD,
            verification_progress(UploadState::Open),
            &[sealed_part()],
            Retry::default(),
            |method, path| {
                if method == Method::POST {
                    assert_eq!(path, format!("/uploads/{UPLOAD}/complete"));
                    assert_eq!(completes, polls);
                    completes += 1;
                    return if completes == 1 {
                        Ok(verification_progress(UploadState::Verifying))
                    } else {
                        Err(Error::network())
                    };
                }
                assert_eq!(path, format!("/uploads/{UPLOAD}"));
                polls += 1;
                Ok(verification_progress(UploadState::Open))
            },
        )
        .unwrap_err();
        assert_eq!(error.code, "network_error");
        assert_eq!(completes, 5);
        assert_eq!(polls, 4);
    }

    #[test]
    fn lost_complete_is_reconciled_without_spending_another_attempt() {
        let mut completes = 0;
        let mut polls = 0u32;
        wait_for_verification(
            UPLOAD,
            verification_progress(UploadState::Open),
            &[sealed_part()],
            Retry::default(),
            |method, path| {
                if method == Method::POST {
                    assert_eq!(path, format!("/uploads/{UPLOAD}/complete"));
                    completes += 1;
                    return if completes < 5 {
                        Err(Error::network())
                    } else {
                        Ok(verification_progress(UploadState::Verified))
                    };
                }
                assert_eq!(path, format!("/uploads/{UPLOAD}"));
                polls += 1;
                Ok(verification_progress(if polls.is_multiple_of(2) {
                    UploadState::Open
                } else {
                    UploadState::Verifying
                }))
            },
        )
        .unwrap();
        assert_eq!(completes, 5);
        assert_eq!(polls, 8);
    }

    #[test]
    fn a_live_worker_retry_honors_the_retry_after_delay() {
        let guard = TransferAuthority::fixture(
            "fixture",
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
        );
        let retry = Retry::worker(&guard);
        let delay = Duration::from_millis(275);
        let start = Instant::now();
        let mut attempts = 0;
        retry
            .run(|| {
                attempts += 1;
                if attempts == 1 {
                    return Err(unavailable(delay));
                }
                assert!(start.elapsed() >= delay);
                Ok(())
            })
            .unwrap();
        assert_eq!(attempts, 2);
    }

    #[test]
    fn a_worker_retry_stops_waiting_on_interrupt_or_authority_loss() {
        for interrupt in [false, true] {
            let live = Arc::new(AtomicBool::new(true));
            let interrupted = Arc::new(AtomicBool::new(false));
            let guard =
                TransferAuthority::fixture("fixture", Arc::clone(&live), Arc::clone(&interrupted));
            let (attempted, entered) = mpsc::sync_channel(0);
            thread::scope(|scope| {
                let retry = scope.spawn(|| {
                    let mut attempts = 0;
                    let result: Result<()> = Retry::worker(&guard).run(|| {
                        attempts += 1;
                        if attempts == 1 {
                            attempted.send(()).unwrap();
                        }
                        Err(unavailable(Duration::from_secs(5)))
                    });
                    assert_eq!(attempts, 1);
                    result.unwrap_err()
                });
                entered.recv_timeout(Duration::from_secs(2)).unwrap();
                thread::sleep(Duration::from_millis(25));
                let stopped = Instant::now();
                if interrupt {
                    interrupted.store(true, Ordering::Release);
                } else {
                    live.store(false, Ordering::Release);
                }
                let error = retry.join().unwrap();
                assert!(stopped.elapsed() < Duration::from_secs(2));
                assert_eq!(
                    error.code,
                    if interrupt {
                        "interrupted"
                    } else {
                        "stale_lease"
                    }
                );
            });
        }
    }

    #[test]
    fn a_collection_deadline_stops_retry_after_without_another_attempt() {
        let start = Instant::now();
        let retry = Retry::collection(Some(start + Duration::from_millis(100)));
        let mut attempts = 0;
        let result: Result<()> = retry.run(|| {
            attempts += 1;
            Err(unavailable(Duration::from_secs(5)))
        });
        assert!(deadline_reached(&result.unwrap_err()));
        assert_eq!(attempts, 1);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn prepared_upload_checks_the_file_before_reserving() {
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&temporary, false).unwrap();
        let name = local::unique();
        let scratch = parent.mkdir(&name).unwrap();
        std::fs::write(scratch.path.join("frozen"), b"edited").unwrap();
        let key = local::unique();
        let result = upload(
            |_, _| panic!("a modified prepared file must not start a transfer"),
            &key,
            &json!({"size": 6, "sha256": local::hash(b"frozen")}),
            scratch.data_file("frozen").unwrap(),
            &scratch,
            Some(&local::unique()),
            Retry::default(),
        );
        assert_eq!(result.err().unwrap().code, "integrity_error");
        assert!(
            scratch
                .stat(format!("transfer-{key}.json"))
                .unwrap()
                .is_none()
        );
        parent.discard_tree(&name, &scratch).unwrap();
    }
}
