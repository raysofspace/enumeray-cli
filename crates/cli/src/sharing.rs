mod cancellation_control;
mod log_spool;
mod output_tree;
mod shutdown;

use crate::access;
use crate::data_tree::{self, Kind, SnapshotPlan, directory_at, split};
use crate::local::{self, Dir, canonical, required_id, required_number, required_string};
use crate::net::{self, Session};
use crate::publication::{self, Program, Release};
use crate::submission::copy_hashed;
use crate::transfer::{self, Blob};
use crate::worker_session::{Validity, Worker};
use crate::{Error, Output, Result, terminal_line};
use reqwest::{Method, StatusCode};
use rustix::fs::{FlockOperation, Mode, OFlags, Stat, fcntl_getfl, fcntl_setfl, flock, fstat};
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process_group, test_kill_process_group, waitid,
};
use serde_json::{Value, json};
use shutdown::Shutdown;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::num::NonZeroU32;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub const SUPERVISOR: &str = "enumeray-local-supervisor";
const PRIVATE: Mode = Mode::from_bits_truncate(0o600);
const OUTPUT_SNAPSHOT: &str = "output-snapshot";
const PREPARED_RESULT: &str = "prepared-result.json";
const OUTPUT_SNAPSHOT_OWNER: &str = "output-snapshot-owner.json";
const OUTPUT_SNAPSHOT_MARKER: &str = "owner";
const OUTPUT_WARNING_REPORTED: &str = "limit-warning-reported";
const UNPROVEN_EXECUTION: &str = "unproven-execution.json";
const SUPERVISOR_LOCK: &str = "supervisor.lock";

#[derive(Default)]
pub struct Limits {
    pub parallel: Option<NonZeroU32>,
    pub queued: Option<Option<NonZeroU32>>,
    pub input_bytes: Option<Option<u64>>,
    pub output_bytes: Option<Option<u64>>,
}

#[derive(Clone)]
struct VersionRecord {
    version_id: String,
    digest: String,
    candidate: Value,
    registration_key: String,
    published: bool,
    staged: bool,
}

impl VersionRecord {
    fn to_json(&self) -> Value {
        json!({
            "schema_version": 1,
            "version_id": self.version_id,
            "digest": self.digest,
            "candidate": self.candidate,
            "registration_key": self.registration_key,
            "published": self.published,
            "staged": self.staged,
        })
    }

    fn from_json(version: &str, value: &Value) -> Result<Self> {
        let digest = required_string(value, "digest")?;
        let registration_key = required_string(value, "registration_key")?;
        let candidate = &value["candidate"];
        if value["schema_version"] != 1
            || !local::uuid(version)
            || required_string(value, "version_id")? != version
            || digest.len() != 64
            || !local::lower_hex(digest)
            || !local::uuid(registration_key)
            || !candidate.is_object()
            || candidate["digest"] != digest
            || !candidate["smoke_test"].is_boolean()
            || !value["published"].is_boolean()
            || !value["staged"].is_boolean()
        {
            return Err(Error::local("The saved version record is invalid"));
        }
        Ok(Self {
            version_id: version.to_owned(),
            digest: digest.to_owned(),
            candidate: candidate.clone(),
            registration_key: registration_key.to_owned(),
            published: value["published"] == true,
            staged: value["staged"] == true,
        })
    }
}

fn load_version_records(home: &Dir) -> Result<BTreeMap<String, VersionRecord>> {
    let directory = home.ensure("versions")?;
    let mut records = BTreeMap::new();
    for name in directory.names()? {
        let Some(version) = name.strip_suffix(".json") else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let value = directory.json(&name)?;
        let record = VersionRecord::from_json(version, &value)?;
        records.insert(version.to_owned(), record);
    }
    Ok(records)
}

fn save_version_record(home: &Dir, record: &VersionRecord) -> Result<()> {
    home.ensure("versions")?
        .write_json(&format!("{}.json", record.version_id), &record.to_json())
}

fn cleanup_release_copies(home: &Dir) -> Result<()> {
    let cleanup = home.ensure("release-cleanup")?;
    for name in cleanup.names()? {
        if name.starts_with('.') {
            continue;
        }
        let detached = cleanup.child(&name)?;
        if !detached.same_mount_as(&cleanup)? {
            continue;
        }
        let _ = cleanup.discard_tree(&name, &detached);
    }
    Ok(())
}

fn release_unavailable_error(share: &str, version: &str, cause: &str) -> Error {
    Error::new(
        1,
        "release_unavailable",
        "The active staged release could not be verified. Restore the exact release before restarting.",
    )
    .with_details(json!({
        "share": share,
        "version_id": version,
        "cause": cause,
    }))
}

enum CandidateStatus {
    NoChange,
    Pending,
    Failed(Error),
}

enum LocalTrial {
    Missing,
    Passed(Value),
    Running,
    Failed,
    Unknown,
}

fn attempt_expectations(home: &Dir) -> Result<Option<(Option<String>, u64)>> {
    if home.stat("publication-attempt.json")?.is_none() {
        return Ok(None);
    }
    let saved = home.json("publication-attempt.json")?;
    let version = match saved.get("expected_version_id") {
        Some(Value::Null) => None,
        Some(Value::String(version)) if local::uuid(version) => Some(version.clone()),
        _ => return Err(Error::local("The saved activation expectation is invalid")),
    };
    let sequence = required_number(&saved, "expected_activation_seq")?;
    Ok(Some((version, sequence)))
}

fn save_attempt_expectations(home: &Dir, version: Option<&str>, sequence: u64) -> Result<()> {
    home.write_json(
        "publication-attempt.json",
        &json!({
            "expected_version_id": version,
            "expected_activation_seq": sequence,
        }),
    )
}

fn cleanup_pending_files(home: &Dir) -> Result<()> {
    for name in [
        "registration.json",
        "publication-attempt.json",
        "activation.json",
    ] {
        if home.stat(name)?.is_some() {
            home.remove_file(name)?;
        }
    }
    Ok(())
}

fn save_pending_activation(
    home: &Dir,
    version_id: &str,
    request: &Value,
) -> Result<(String, Value)> {
    if home.stat("activation.json")?.is_some() {
        let saved = home.json("activation.json")?;
        if saved["version_id"] == version_id && saved["request"] == *request {
            return Ok((required_id(&saved, "idempotency_key")?.to_owned(), saved));
        }
    }
    let key = local::unique();
    let saved = json!({
        "version_id": version_id,
        "idempotency_key": key,
        "request": request,
    });
    home.write_json("activation.json", &saved)?;
    Ok((key, saved))
}

fn inspect_local_trial(home: &Dir, trial_id: &str, digest: &str) -> Result<LocalTrial> {
    let trials = home.ensure("trials")?;
    if trials.stat(trial_id)?.is_none() {
        return Ok(LocalTrial::Missing);
    }
    let job = trials.child(trial_id)?;
    if job.stat("trial.json")?.is_none() {
        return Ok(LocalTrial::Missing);
    }
    let record = job.json("trial.json")?;
    if record["trial_id"] != trial_id || record["digest"] != digest {
        return Ok(LocalTrial::Unknown);
    }
    match record["state"].as_str() {
        Some("passed") => match saved_trial_pass(&job, trial_id, digest) {
            Ok(true) => Ok(LocalTrial::Passed(json!({
                "trial_id": trial_id,
                "digest": digest,
                "outcome": "passed",
            }))),
            _ => Ok(LocalTrial::Unknown),
        },
        Some("intent" | "running") => Ok(LocalTrial::Running),
        Some("failed" | "timed_out") => Ok(LocalTrial::Failed),
        Some("interrupted") if record["process_group"].is_null() => Ok(LocalTrial::Failed),
        Some("interrupted") => Ok(LocalTrial::Running),
        _ => Ok(LocalTrial::Unknown),
    }
}

fn register_candidate(
    session: &Session,
    home: &Dir,
    share: &str,
    records: &mut BTreeMap<String, VersionRecord>,
    release: &Release,
    key: &str,
) -> Result<(VersionRecord, Option<String>)> {
    let candidate = release.candidate();
    home.write_json(
        "registration.json",
        &json!({
            "request": candidate,
            "idempotency_key": key,
        }),
    )?;
    let published = confirm_registration(session, share, &candidate, key)?;
    let version_id = required_id(&published, "version_id")?.to_owned();
    let trial_id = published["trial_id"].as_str().map(str::to_owned);
    let already_published = records
        .get(&version_id)
        .is_some_and(|record| record.published);
    let record = VersionRecord {
        version_id: version_id.clone(),
        digest: release.digest.clone(),
        candidate,
        registration_key: key.to_owned(),
        published: already_published,
        staged: true,
    };
    save_version_record(home, &record)?;
    records.insert(version_id.clone(), record.clone());
    Ok((record, trial_id))
}

#[derive(Clone)]
struct PendingCandidate {
    record: VersionRecord,
    release: Arc<Release>,
    expected_version_id: Option<String>,
    expected_activation_seq: u64,
    desired_name: String,
    trial_id: Option<String>,
    attestation: Option<Value>,
}

struct ServeState<'a> {
    session: &'a Session,
    project: &'a Dir,
    home: &'a Dir,
    releases_dir: &'a Dir,
    cleanup_dir: &'a Dir,
    share: &'a str,
    worker_id: &'a str,
    records: BTreeMap<String, VersionRecord>,
    releases: Arc<Mutex<BTreeMap<String, Arc<Release>>>>,
    claimable: BTreeSet<String>,
    active_version: Option<String>,
    active_name: Option<String>,
    sequence: u64,
    pending: Option<PendingCandidate>,
    trial: Option<Receiver<Result<Value>>>,
    lease_ready: bool,
    lease_response: Value,
    invite: Option<&'a str>,
    invited: bool,
    announced: Option<(String, String)>,
    next_maintenance: Instant,
}

struct LifecycleContext<'a> {
    session: &'a Session,
    project: &'a Dir,
    home: &'a Dir,
    releases_dir: &'a Dir,
    cleanup_dir: &'a Dir,
    runs: &'a Dir,
    share: &'a str,
    worker_id: &'a str,
    worker: &'a Worker,
    authority: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    shutdown: &'a Shutdown,
    output: &'a Output,
}

impl<'a> ServeState<'a> {
    fn release(&self, version: &str) -> Result<Arc<Release>> {
        self.releases
            .lock()
            .map_err(|_| Error::local("Could not read the staged releases"))?
            .get(version)
            .cloned()
            .ok_or_else(|| Error::local("The pinned staged release is unavailable"))
    }

    fn insert_release(&self, version: &str, release: Arc<Release>) -> Result<()> {
        self.releases
            .lock()
            .map_err(|_| Error::local("Could not update the staged releases"))?
            .insert(version.to_owned(), release);
        Ok(())
    }

    fn sorted_claimable(&self) -> Vec<String> {
        self.claimable.iter().cloned().collect()
    }

    fn set_lease_ready(&mut self, worker: &Worker, versions: &[String]) -> Result<Value> {
        let mut versions = versions.to_vec();
        versions.sort();
        versions.dedup();
        let response = worker.renew(&json!({
            "lease_id": worker.lease,
            "ready": true,
            "ready_versions": versions,
        }))?;
        if response["ready"] != true || response["ready_versions"] != json!(versions) {
            return Err(Error::local(
                "The service did not accept the verified release set",
            ));
        }
        self.lease_response = response.clone();
        self.lease_ready = true;
        self.claimable = versions.into_iter().collect();
        Ok(response)
    }

    fn emit_ready(&mut self, output: &Output) -> Result<()> {
        let version = self
            .active_version
            .clone()
            .ok_or_else(|| Error::local("No active publication is available"))?;
        let name = self
            .active_name
            .clone()
            .ok_or_else(|| Error::local("The active publication has no name"))?;
        publication::label(&name)?;
        output.emit(
            "ready",
            json!({
                "share": self.share,
                "version_id": version,
                "name": name,
                "online": true,
                "max_queued": self.lease_response["max_queued"],
                "max_input_bytes": self.lease_response["max_input_bytes"],
                "max_output_bytes": self.lease_response["max_output_bytes"],
            }),
        )?;
        self.announced = Some((version, name));
        Ok(())
    }

    fn maybe_invite(&mut self, output: &Output, shutdown: &Shutdown) -> Result<()> {
        if self.invited || shutdown.draining() || shutdown.interrupted() {
            return Ok(());
        }
        let Some(email) = self.invite else {
            return Ok(());
        };
        self.invited = true;
        let handoff = access::invite_interruptible(
            self.session,
            self.project,
            self.share,
            email,
            Some(shutdown.owner_io_stop()),
        )
        .and_then(|invited| output.emit("invited", invited));
        if let Err(error) = handoff
            && !shutdown.draining()
            && !shutdown.interrupted()
        {
            access::report_invitation_failure(output, error, self.share);
        }
        Ok(())
    }

    fn update_record(&mut self, record: VersionRecord) -> Result<()> {
        save_version_record(self.home, &record)?;
        self.records.insert(record.version_id.clone(), record);
        Ok(())
    }

    fn prepare_candidate(
        &mut self,
        active_available: bool,
        active_digest: Option<&str>,
        name_override: Option<&str>,
    ) -> Result<CandidateStatus> {
        if self.home.stat("registration.json")?.is_some() {
            let registration = self.home.json("registration.json")?;
            let candidate = &registration["request"];
            let digest = required_string(candidate, "digest")?;
            if digest.len() != 64 || !local::lower_hex(digest) {
                cleanup_pending_files(self.home)?;
                return Ok(CandidateStatus::Failed(Error::local(
                    "The saved candidate digest is invalid",
                )));
            }
            if active_digest != Some(digest) {
                let release = match Release::open(self.releases_dir, digest) {
                    Ok(release) if release.candidate() == *candidate => Arc::new(release),
                    Ok(_) => {
                        cleanup_pending_files(self.home)?;
                        return Ok(CandidateStatus::Failed(Error::local(
                            "The pending staged release differs from its registration",
                        )));
                    }
                    Err(error) => {
                        cleanup_pending_files(self.home)?;
                        return Ok(CandidateStatus::Failed(
                        Error::new(
                            1,
                            "release_unavailable",
                            "The pending staged release could not be verified. Restore it before retrying.",
                        )
                        .with_details(json!({
                            "share": self.share,
                            "digest": digest,
                            "cause": error.code,
                        })),
                    ));
                    }
                };
                let key = required_id(&registration, "idempotency_key")?.to_owned();
                let published = confirm_registration(self.session, self.share, candidate, &key)?;
                let version_id = required_id(&published, "version_id")?.to_owned();
                let trial_id = published["trial_id"].as_str().map(str::to_owned);
                let mut record = self
                    .records
                    .get(&version_id)
                    .cloned()
                    .unwrap_or(VersionRecord {
                        version_id: version_id.clone(),
                        digest: digest.to_owned(),
                        candidate: candidate.clone(),
                        registration_key: key.clone(),
                        published: false,
                        staged: true,
                    });
                record.digest = digest.to_owned();
                record.candidate = candidate.clone();
                record.registration_key = key;
                record.staged = true;
                if self.active_version.as_deref() == Some(version_id.as_str()) {
                    record.published = true;
                    self.update_record(record)?;
                    self.insert_release(&version_id, release)?;
                    save_release(self.home, &version_id, digest)?;
                    let _ = self.home.remove_file("activation.json");
                    let _ = self.home.remove_file("publication-attempt.json");
                    return Ok(CandidateStatus::NoChange);
                }
                match attempt_expectations(self.home)? {
                    Some((version, sequence))
                        if version.as_deref() != self.active_version.as_deref()
                            || sequence != self.sequence =>
                    {
                        cleanup_pending_files(self.home)?;
                        return Ok(CandidateStatus::Failed(Error::new(
                            1,
                            "version_changed",
                            "The publication changed before activation",
                        )));
                    }
                    Some(_) => {}
                    None => save_attempt_expectations(
                        self.home,
                        self.active_version.as_deref(),
                        self.sequence,
                    )?,
                }
                if self.home.stat("activation.json")?.is_some() {
                    let previous = self.home.json("activation.json")?;
                    if previous["version_id"] == version_id {
                        // The previous process's lease is fenced. The publication pair
                        // still matches, so a fresh activation may be attempted under
                        // this session after the candidate's trial is again confirmed.
                        self.home.remove_file("activation.json")?;
                    }
                }
                self.update_record(record.clone())?;
                self.insert_release(&version_id, Arc::clone(&release))?;
                let desired_name = match name_override {
                    Some(name) => name.to_owned(),
                    None => match &self.active_name {
                        Some(name) => name.clone(),
                        None => release.name()?.to_owned(),
                    },
                };
                if candidate["smoke_test"] != true {
                    self.pending = Some(PendingCandidate {
                        record,
                        release,
                        expected_version_id: self.active_version.clone(),
                        expected_activation_seq: self.sequence,
                        desired_name,
                        trial_id: None,
                        attestation: Some(Value::Null),
                    });
                    return Ok(CandidateStatus::Pending);
                }
                let Some(trial_id) = trial_id else {
                    cleanup_pending_files(self.home)?;
                    return Ok(CandidateStatus::Failed(Error::local(
                        "A required smoke trial has no reserved trial identity",
                    )));
                };
                match inspect_local_trial(self.home, &trial_id, digest)? {
                    LocalTrial::Passed(proof) => {
                        self.pending = Some(PendingCandidate {
                            record,
                            release,
                            expected_version_id: self.active_version.clone(),
                            expected_activation_seq: self.sequence,
                            desired_name,
                            trial_id: Some(trial_id),
                            attestation: Some(proof),
                        });
                        return Ok(CandidateStatus::Pending);
                    }
                    LocalTrial::Missing | LocalTrial::Running => {
                        self.pending = Some(PendingCandidate {
                            record,
                            release,
                            expected_version_id: self.active_version.clone(),
                            expected_activation_seq: self.sequence,
                            desired_name,
                            trial_id: Some(trial_id),
                            attestation: None,
                        });
                        return Ok(CandidateStatus::Pending);
                    }
                    LocalTrial::Failed => {
                        cleanup_pending_files(self.home)?;
                    }
                    LocalTrial::Unknown => {
                        return Ok(CandidateStatus::Failed(Error::new(
                            1,
                            "trial_unknown",
                            "The previous smoke trial launch is uncertain; restore or investigate it before retrying.",
                        )));
                    }
                }
            }
        }

        save_attempt_expectations(self.home, self.active_version.as_deref(), self.sequence)?;
        let active_release_present = match active_digest {
            Some(digest) => self.releases_dir.stat(digest)?.is_some(),
            None => false,
        };
        let release = match publication::stage(self.project, self.releases_dir) {
            Ok(release) => release,
            Err(error) => {
                let _ = self.home.remove_file("publication-attempt.json");
                return Ok(CandidateStatus::Failed(error));
            }
        };
        if active_digest == Some(release.digest.as_str()) {
            if !active_release_present {
                let installed = self.releases_dir.child(&release.digest)?;
                self.releases_dir
                    .discard_tree(&release.digest, &installed)?;
            }
            let _ = self.home.remove_file("publication-attempt.json");
            return Ok(CandidateStatus::NoChange);
        }
        let key = local::unique();
        let (record, trial_id) = register_candidate(
            self.session,
            self.home,
            self.share,
            &mut self.records,
            &release,
            &key,
        )?;
        if self.active_version.as_deref() == Some(record.version_id.as_str()) {
            cleanup_pending_files(self.home)?;
            return Ok(CandidateStatus::NoChange);
        }
        let release = Arc::new(release);
        self.insert_release(&record.version_id, Arc::clone(&release))?;
        let desired_name = match name_override {
            Some(name) => name.to_owned(),
            None => match &self.active_name {
                Some(name) => name.clone(),
                None => release.name()?.to_owned(),
            },
        };
        let mut pending = PendingCandidate {
            record,
            release,
            expected_version_id: self.active_version.clone(),
            expected_activation_seq: self.sequence,
            desired_name,
            trial_id: trial_id.clone(),
            attestation: None,
        };
        if pending.record.candidate["smoke_test"] == true {
            let Some(trial_id) = trial_id else {
                cleanup_pending_files(self.home)?;
                return Ok(CandidateStatus::Failed(Error::local(
                    "A required smoke trial has no reserved trial identity",
                )));
            };
            match inspect_local_trial(self.home, &trial_id, &pending.record.digest)? {
                LocalTrial::Passed(proof) => pending.attestation = Some(proof),
                LocalTrial::Missing | LocalTrial::Running => {}
                LocalTrial::Failed | LocalTrial::Unknown => {
                    return Ok(CandidateStatus::Failed(Error::new(
                        1,
                        "trial_unknown",
                        "The newly registered smoke trial has invalid saved evidence",
                    )));
                }
            }
        } else {
            pending.attestation = Some(Value::Null);
        }
        self.pending = Some(pending);
        let _ = active_available;
        Ok(CandidateStatus::Pending)
    }

    fn prepare_name_change(&mut self, new_name: &str) -> Result<bool> {
        let Some(active) = self.active_version.clone() else {
            return Ok(false);
        };
        if self.active_name.as_deref() == Some(new_name) {
            return Ok(false);
        }
        let Some(record) = self.records.get(&active).cloned() else {
            return Err(Error::local(
                "The active version has no saved publication record",
            ));
        };
        let release = self.release(&active)?;
        let (trial_id, attestation) = if record.candidate["smoke_test"] == true {
            let (candidate, key) = if self.home.stat("registration.json")?.is_some() {
                let registration = self.home.json("registration.json")?;
                let candidate = &registration["request"];
                if candidate != &record.candidate {
                    return Err(Error::local(
                        "The active registration differs from the staged release",
                    ));
                }
                (
                    candidate.clone(),
                    required_id(&registration, "idempotency_key")?.to_owned(),
                )
            } else {
                (record.candidate.clone(), record.registration_key.clone())
            };
            let published = confirm_registration(self.session, self.share, &candidate, &key)?;
            if published["version_id"] != active {
                return Err(Error::new(
                    1,
                    "version_changed",
                    "The publication changed before activation",
                ));
            }
            let id = published["trial_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| {
                    Error::new(
                        1,
                        "trial_required",
                        "The active smoke trial identity is unavailable",
                    )
                })?;
            let proof = match inspect_local_trial(self.home, &id, &record.digest)? {
                LocalTrial::Passed(proof) => proof,
                _ => {
                    return Err(Error::new(
                        1,
                        "trial_required",
                        "The active smoke trial proof is unavailable for reactivation",
                    ));
                }
            };
            (Some(id), Some(proof))
        } else {
            (None, Some(Value::Null))
        };
        self.pending = Some(PendingCandidate {
            record,
            release,
            expected_version_id: Some(active),
            expected_activation_seq: self.sequence,
            desired_name: new_name.to_owned(),
            trial_id,
            attestation,
        });
        Ok(true)
    }

    fn activate_pending(
        &mut self,
        worker: &Worker,
        shutdown: &Shutdown,
        output: &Output,
    ) -> Result<bool> {
        let Some(candidate) = self.pending.clone() else {
            return Ok(false);
        };
        let Some(attestation) = candidate.attestation.clone() else {
            return Ok(false);
        };
        if shutdown.draining() {
            return Ok(false);
        }
        let first_publication = self.active_version.is_none();
        if first_publication
            && !self.lease_ready
            && let Err(error) = self.set_lease_ready(worker, &[])
        {
            let _ = cleanup_pending_files(self.home);
            self.pending = None;
            return Err(error);
        }
        let replacement = self.active_version.is_some() && !self.lease_ready;
        let mut activation = json!({
            "expected_version_id": candidate.expected_version_id,
            "expected_activation_seq": candidate.expected_activation_seq,
            "worker_id": self.worker_id,
            "lease_id": worker.lease,
            "name": candidate.desired_name,
            "trial": attestation,
        });
        if replacement {
            activation["open_admission"] = json!(true);
        }
        let (key, saved) =
            save_pending_activation(self.home, &candidate.record.version_id, &activation)?;
        let endpoint = format!(
            "/shares/{}/versions/{}/activate",
            self.share, candidate.record.version_id
        );
        let send = |key: &str, body: &Value| -> Result<Value> {
            self.session
                .request(Method::POST, &endpoint)
                .key(key)
                .value(body)?
                .interruptible(shutdown.owner_io_stop())
                .transfer_json(&[200])
        };
        let mut outcome = send(&key, &activation);
        if outcome.as_ref().is_err_and(|error| error.retryable())
            && !shutdown.interrupted()
            && worker.validity().is_ok()
        {
            outcome = send(&key, &activation);
        }
        let description = match outcome {
            Ok(description) => description,
            Err(error) if shutdown.interrupted() || error.code == "interrupted" => {
                return Err(error);
            }
            Err(error) if error.code == "stale_lease" || worker.validity().is_err() => {
                let current = access::describe_interruptible(
                    self.session,
                    self.share,
                    shutdown.owner_io_stop(),
                )?;
                if current["share"] == self.share
                    && current["version_id"] == candidate.record.version_id
                    && current["name"] == candidate.desired_name
                {
                    current
                } else {
                    return Err(error);
                }
            }
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "version_changed" | "share_offline" | "invalid_transition" | "trial_required"
                ) =>
            {
                let _ = cleanup_pending_files(self.home);
                self.pending = None;
                if first_publication {
                    return Err(error);
                }
                report_candidate_error(output, error, self.share)?;
                return Ok(false);
            }
            Err(error) => match access::describe_interruptible(
                self.session,
                self.share,
                shutdown.owner_io_stop(),
            ) {
                Ok(current)
                    if current["share"] == self.share
                        && current["version_id"] == candidate.record.version_id
                        && current["name"] == candidate.desired_name =>
                {
                    current
                }
                _ => return Err(error),
            },
        };
        if description["share"] != self.share
            || description["version_id"] != candidate.record.version_id
            || description["online"] != true
        {
            return Err(Error::local(
                "The expected release did not become available",
            ));
        }
        let version = candidate.record.version_id.clone();
        let name = required_string(&description, "name")?.to_owned();
        let next_sequence = candidate.expected_activation_seq + 1;
        self.active_version = Some(version.clone());
        self.active_name = Some(name);
        self.sequence = next_sequence;
        let mut record = candidate.record;
        record.published = true;
        record.staged = true;
        self.update_record(record)?;
        self.insert_release(&version, Arc::clone(&candidate.release))?;
        save_release(self.home, &version, &candidate.release.digest)?;
        if replacement {
            self.claimable = BTreeSet::from([version.clone()]);
        } else {
            self.claimable.insert(version.clone());
        }
        self.lease_ready = true;
        self.lease_response["ready"] = json!(true);
        self.lease_response["ready_versions"] = json!(self.sorted_claimable());
        let mut archived = saved;
        archived["response"] = description;
        self.home
            .ensure("activations")?
            .write_json(&format!("{version}-{next_sequence}.json"), &archived)?;
        let _ = self.home.remove_file("activation.json");
        let _ = self.home.remove_file("publication-attempt.json");
        self.pending = None;
        shutdown.serving()?;
        self.emit_ready(output)?;
        self.maybe_invite(output, shutdown)?;
        Ok(true)
    }

    fn maintain(
        &mut self,
        worker: &Worker,
        shutdown: &Shutdown,
        output: &Output,
        task_versions: &BTreeSet<String>,
    ) -> Result<()> {
        let _ = cleanup_release_copies(self.home);
        let records: Vec<VersionRecord> = self.records.values().cloned().collect();
        for record in records {
            if !record.published || !record.staged {
                continue;
            }
            let present = self
                .releases
                .lock()
                .map_err(|_| Error::local("Could not read the staged releases"))?
                .contains_key(&record.version_id);
            if !present
                && let Ok(release) = Release::open(self.releases_dir, &record.digest)
                && release.candidate() == record.candidate
            {
                self.insert_release(&record.version_id, Arc::new(release))?;
            }
        }

        if let Some(active) = self.active_version.clone()
            && !self.lease_ready
            && self
                .releases
                .lock()
                .map_err(|_| Error::local("Could not read the staged releases"))?
                .contains_key(&active)
        {
            match self.set_lease_ready(worker, std::slice::from_ref(&active)) {
                Ok(_) => {
                    shutdown.serving()?;
                    self.emit_ready(output)?;
                    if self.pending.is_none() {
                        self.maybe_invite(output, shutdown)?;
                    }
                }
                Err(error) if error.retryable() => {}
                Err(error) if error.http_status == Some(404) => {
                    return Err(Error::local("The active version is not published"));
                }
                Err(error) => return Err(error),
            }
        }

        if self.lease_ready {
            let active = self.active_version.clone();
            let extras: Vec<String> = {
                let releases = self
                    .releases
                    .lock()
                    .map_err(|_| Error::local("Could not read the staged releases"))?;
                self.records
                    .values()
                    .filter(|record| {
                        record.published
                            && record.staged
                            && !self.claimable.contains(&record.version_id)
                            && releases.contains_key(&record.version_id)
                    })
                    .map(|record| record.version_id.clone())
                    .collect()
            };
            for version in extras {
                let mut next = self.claimable.clone();
                next.insert(version.clone());
                if let Some(active) = &active {
                    next.insert(active.clone());
                }
                let versions: Vec<_> = next.into_iter().collect();
                match self.set_lease_ready(worker, &versions) {
                    Ok(_) => {}
                    Err(error) if error.http_status == Some(404) => {
                        if let Some(record) = self.records.get_mut(&version) {
                            record.published = false;
                            save_version_record(self.home, record)?;
                        }
                        self.releases
                            .lock()
                            .map_err(|_| Error::local("Could not update the staged releases"))?
                            .remove(&version);
                    }
                    Err(error) if error.retryable() => break,
                    Err(error) => return Err(error),
                }
            }
        }

        if shutdown.draining() {
            return Ok(());
        }
        let mut in_use: BTreeSet<String> = task_versions.clone();
        if let Some(active) = &self.active_version {
            in_use.insert(active.clone());
        }
        if let Some(pending) = &self.pending {
            in_use.insert(pending.record.version_id.clone());
        }
        let candidates: Vec<VersionRecord> = self
            .records
            .values()
            .filter(|record| {
                record.published && record.staged && !in_use.contains(&record.version_id)
            })
            .cloned()
            .collect();
        for record in candidates {
            if !self
                .releases
                .lock()
                .map_err(|_| Error::local("Could not read the staged releases"))?
                .contains_key(&record.version_id)
            {
                continue;
            }
            let path = format!("/worker/versions/{}/reclamation", record.version_id);
            let decision = match worker.request(Method::GET, &path)?.json(&[200]) {
                Ok(decision) => decision,
                Err(error) if error.retryable() => break,
                Err(error) if error.http_status == Some(404) => continue,
                Err(error) => return Err(error),
            };
            if decision["version_id"].as_str() != Some(record.version_id.as_str())
                || decision["digest"].as_str() != Some(record.digest.as_str())
                || decision["lease_id"].as_str() != Some(worker.lease.as_str())
            {
                return Err(Error::local(
                    "The reclamation decision does not match its request",
                ));
            }
            if decision["reclaimable"] != true {
                continue;
            }
            if self.claimable.contains(&record.version_id) {
                let mut next = self.claimable.clone();
                next.remove(&record.version_id);
                let versions: Vec<_> = next.into_iter().collect();
                if self.lease_ready && self.set_lease_ready(worker, &versions).is_err() {
                    continue;
                }
            }
            if self.releases_dir.stat(&record.digest)?.is_none() {
                self.releases
                    .lock()
                    .map_err(|_| Error::local("Could not update the staged releases"))?
                    .remove(&record.version_id);
                let mut updated = record;
                updated.staged = false;
                self.update_record(updated)?;
                continue;
            }
            let cleanup_name = format!("{}.{}", record.digest, local::unique());
            self.releases_dir
                .rename(&record.digest, self.cleanup_dir, &cleanup_name)?;
            self.releases
                .lock()
                .map_err(|_| Error::local("Could not update the staged releases"))?
                .remove(&record.version_id);
            let mut updated = record;
            updated.staged = false;
            self.update_record(updated)?;
            if let Ok(detached) = self.cleanup_dir.child(&cleanup_name) {
                let _ = self.cleanup_dir.discard_tree(&cleanup_name, &detached);
            }
            break;
        }
        Ok(())
    }
}

fn run_lifecycle(
    ctx: LifecycleContext<'_>,
    active: Option<String>,
    sequence: u64,
    lease_response: Value,
    max_parallel: usize,
    name: Option<&str>,
    invite: Option<&str>,
) -> Result<()> {
    let LifecycleContext {
        session,
        project,
        home,
        releases_dir,
        cleanup_dir,
        runs,
        share,
        worker_id,
        worker,
        authority,
        interrupted,
        shutdown,
        output,
    } = ctx;
    shutdown.check()?;
    let queued = recover(worker, runs)?;
    cleanup_release_copies(home)?;
    let mut records = load_version_records(home)?;
    let release_map: Arc<Mutex<BTreeMap<String, Arc<Release>>>> =
        Arc::new(Mutex::new(BTreeMap::new()));

    let mut active_available = false;
    let mut active_digest: Option<String> = None;
    let mut active_error: Option<Error> = None;
    if let Some(version) = active.as_deref() {
        let saved_active = if home.stat("active.json")?.is_some() {
            Some(home.json("active.json")?)
        } else {
            None
        };
        if let Some(record) = records.get(version).cloned() {
            active_digest = Some(record.digest.clone());
            let digest = record.digest.clone();
            if active_error.is_none()
                && saved_active.as_ref().is_some_and(|saved| {
                    saved["version_id"] == version && saved["digest"] != digest
                })
            {
                active_error = Some(release_unavailable_error(
                    share,
                    version,
                    "active_digest_mismatch",
                ));
            }
            if active_error.is_none() {
                match Release::open(releases_dir, &digest) {
                    Ok(release) if release.candidate() == record.candidate => {
                        active_available = true;
                        release_map
                            .lock()
                            .map_err(|_| Error::local("Could not update the staged releases"))?
                            .insert(version.to_owned(), Arc::new(release));
                        if !record.published {
                            let mut updated = record;
                            updated.published = true;
                            save_version_record(home, &updated)?;
                            records.insert(version.to_owned(), updated);
                        }
                        if saved_active.as_ref().is_none_or(|saved| {
                            saved["version_id"] != version || saved["digest"] != digest
                        }) {
                            save_release(home, version, &digest)?;
                        }
                        if home.stat("activation.json")?.is_some() {
                            let saved = home.json("activation.json")?;
                            if saved["version_id"] == version {
                                home.remove_file("activation.json")?;
                            }
                        }
                    }
                    Ok(_) => {
                        active_error = Some(release_unavailable_error(
                            share,
                            version,
                            "release_contract_mismatch",
                        ));
                    }
                    Err(error) => {
                        active_error = Some(release_unavailable_error(share, version, &error.code));
                    }
                }
            }
        } else {
            match resume_release(session, home, releases_dir, share, version) {
                Ok((release, _trial)) => {
                    let key = if home.stat("registration.json")?.is_some() {
                        required_id(&home.json("registration.json")?, "idempotency_key")?.to_owned()
                    } else {
                        local::unique()
                    };
                    let record = VersionRecord {
                        version_id: version.to_owned(),
                        digest: release.digest.clone(),
                        candidate: release.candidate(),
                        registration_key: key,
                        published: true,
                        staged: true,
                    };
                    save_version_record(home, &record)?;
                    records.insert(version.to_owned(), record);
                    active_digest = Some(release.digest.clone());
                    active_available = true;
                    release_map
                        .lock()
                        .map_err(|_| Error::local("Could not update the staged releases"))?
                        .insert(version.to_owned(), Arc::new(release));
                    if let Some(digest) = active_digest.as_deref() {
                        save_release(home, version, digest)?;
                    }
                }
                Err(error) => {
                    active_digest = saved_active.as_ref().and_then(|saved| {
                        (saved["version_id"] == version)
                            .then(|| saved["digest"].as_str().map(str::to_owned))
                            .flatten()
                    });
                    active_error = Some(release_unavailable_error(share, version, &error.code));
                }
            }
        }
    }

    let known: Vec<VersionRecord> = records.values().cloned().collect();
    for record in known {
        if !record.published || !record.staged {
            continue;
        }
        let present = release_map
            .lock()
            .map_err(|_| Error::local("Could not read the staged releases"))?
            .contains_key(&record.version_id);
        if !present
            && let Ok(release) = Release::open(releases_dir, &record.digest)
            && release.candidate() == record.candidate
        {
            release_map
                .lock()
                .map_err(|_| Error::local("Could not update the staged releases"))?
                .insert(record.version_id, Arc::new(release));
        }
    }

    let active_name = if let Some(version) = active.as_deref() {
        let description = access::describe_interruptible(session, share, shutdown.owner_io_stop())?;
        if description["version_id"] != version {
            return Err(Error::new(
                1,
                "version_changed",
                "The publication changed before activation",
            ));
        }
        Some(required_string(&description, "name")?.to_owned())
    } else {
        None
    };

    let mut state = ServeState {
        session,
        project,
        home,
        releases_dir,
        cleanup_dir,
        share,
        worker_id,
        records,
        releases: Arc::clone(&release_map),
        claimable: BTreeSet::new(),
        active_version: active.clone(),
        active_name,
        sequence,
        pending: None,
        trial: None,
        lease_ready: false,
        lease_response,
        invite,
        invited: false,
        announced: None,
        next_maintenance: Instant::now() + Duration::from_secs(1),
    };
    let candidate_status =
        state.prepare_candidate(active_available, active_digest.as_deref(), name)?;

    if active.is_none() {
        match candidate_status {
            CandidateStatus::Pending => {}
            CandidateStatus::Failed(error) => return Err(error),
            CandidateStatus::NoChange => {
                return Err(Error::local("No publication candidate is available"));
            }
        }
    } else if active_available {
        if let CandidateStatus::Failed(error) = candidate_status {
            report_candidate_error(output, error, share)?;
            state.pending = None;
        }
        if state.pending.is_none()
            && let Some(new_name) = name
            && let Err(error) = state.prepare_name_change(new_name)
        {
            report_candidate_error(output, error, share)?;
        }
        let immediate_same_version = state.pending.as_ref().is_some_and(|pending| {
            pending.attestation.is_some()
                && state.active_version.as_deref() == Some(pending.record.version_id.as_str())
        });
        let present: BTreeSet<String> = state
            .releases
            .lock()
            .map_err(|_| Error::local("Could not read the staged releases"))?
            .keys()
            .cloned()
            .collect();
        let mut wanted = BTreeSet::new();
        if let Some(version) = &state.active_version {
            wanted.insert(version.clone());
        }
        for record in state.records.values() {
            if record.published && present.contains(&record.version_id) {
                wanted.insert(record.version_id.clone());
            }
        }
        let wanted: Vec<_> = wanted.into_iter().collect();
        match state.set_lease_ready(worker, &wanted) {
            Ok(_) => {}
            Err(error) if error.http_status == Some(404) => {
                let active = state
                    .active_version
                    .clone()
                    .ok_or_else(|| Error::local("The active version is unavailable"))?;
                state.set_lease_ready(worker, &[active])?;
            }
            Err(error) => return Err(error),
        }
        if !immediate_same_version {
            shutdown.serving()?;
            state.emit_ready(output)?;
            if state.pending.is_none() {
                state.maybe_invite(output, shutdown)?;
            }
        }
    } else {
        match candidate_status {
            CandidateStatus::Pending => {
                let error = active_error.unwrap_or_else(|| {
                    release_unavailable_error(
                        share,
                        active.as_deref().unwrap_or("unknown"),
                        "active_release_unavailable",
                    )
                });
                report_candidate_error(output, error, share)?;
            }
            CandidateStatus::NoChange | CandidateStatus::Failed(_) => {
                return Err(active_error.unwrap_or_else(|| {
                    release_unavailable_error(
                        share,
                        active.as_deref().unwrap_or("unknown"),
                        "active_release_unavailable",
                    )
                }));
            }
        }
    }

    let context = ExecutionContext {
        worker,
        runs,
        releases: Arc::clone(&state.releases),
        share,
        interrupted: Arc::clone(&interrupted),
        authority: Arc::clone(&authority),
    };
    context.run_jobs(home, queued, max_parallel, shutdown, output, &mut state)
}

pub fn serve(
    session: &Session,
    project: &Dir,
    name: Option<&str>,
    invite: Option<&str>,
    limits: Limits,
    drain_on_stop: bool,
    output: &Output,
) -> Result<u8> {
    let shutdown = Shutdown::new(drain_on_stop)?;
    let interrupted = &shutdown.interrupted;
    let project_meta = project.ensure(".enumeray")?;
    // Reject a foreign project before taking its lock or allowing session refresh.
    project_binding(session, &project_meta)?;
    let _project_lock = project_meta.lock("project.lock")?;
    let (binding, home) = prepare_binding(session, &project_meta)?;
    let _worker_lock = home.lock("worker.lock")?;
    let max_parallel = parallel_limit(&home, limits.parallel)?;
    let releases_dir = home.ensure("releases")?;
    let runs = home.ensure("runs")?;
    let cleanup_dir = home.ensure("release-cleanup")?;
    cleanup_release_copies(&home)?;
    let share = required_string(&binding, "share")?;
    let worker_id = required_id(&binding, "worker_id")?;
    let share_path = format!("/shares/{share}");
    let reserved = session.request(Method::PUT, &share_path).json(&[200])?;
    if reserved["share"] != share
        || (!reserved["worker_id"].is_null() && reserved["worker_id"] != worker_id)
    {
        return Err(Error::local(
            "The service reservation differs from the saved worker binding",
        ));
    }
    let sequence = required_number(&reserved, "activation_seq")?;
    let active = match reserved.get("active_version_id") {
        Some(Value::Null) => None,
        Some(Value::String(version)) if local::uuid(version) => Some(version.clone()),
        _ => {
            return Err(Error::local(
                "The service returned an invalid active version",
            ));
        }
    };
    shutdown.check()?;
    let authority = Arc::new(AtomicBool::new(true));
    let worker = Worker::issue(
        session,
        share,
        worker_id,
        Arc::clone(&authority),
        Arc::clone(interrupted),
    )?;
    let mut lease = json!({"lease_id": worker.lease, "ready": false});
    if let Some(limit) = limits.queued {
        lease["max_queued"] = json!(limit);
    }
    if let Some(limit) = limits.input_bytes {
        lease["max_input_bytes"] = json!(limit);
    }
    if let Some(limit) = limits.output_bytes {
        lease["max_output_bytes"] = json!(limit);
    }
    home.write_json("lease.json", &lease)?;
    let mut lease_response = Value::Null;
    for attempt in 0.. {
        match worker.renew(&lease) {
            Ok(response) => {
                lease_response = response;
                break;
            }
            Err(error) if error.retryable() && attempt < 2 => {
                thread::sleep(Duration::from_millis(200))
            }
            Err(error) => return Err(error),
        }
    }
    let maintenance = worker.maintain();
    let result = run_lifecycle(
        LifecycleContext {
            session,
            project,
            home: &home,
            releases_dir: &releases_dir,
            cleanup_dir: &cleanup_dir,
            runs: &runs,
            share,
            worker_id,
            worker: &worker,
            authority: Arc::clone(&authority),
            interrupted: Arc::clone(interrupted),
            shutdown: &shutdown,
            output,
        },
        active,
        sequence,
        lease_response,
        max_parallel,
        name,
        invite,
    );

    let drained = result.is_ok() && !shutdown.interrupted();
    let mut released = if drained {
        transfer::Retry::interruptible(interrupted).run(|| worker.release())
    } else {
        worker.release()
    };
    if released
        .as_ref()
        .is_err_and(|error| error.code == "interrupted")
    {
        // A second interrupt can stop the graceful release retry before the
        // next attempt. Still make the ordinary best-effort detach request.
        released = worker.release();
    }
    maintenance.stop();
    if shutdown.interrupted() {
        if released.is_err() {
            eprintln!("{}", drain_release_error(&worker));
        }
        output.emit(
            "interrupted",
            json!({"code": "interrupted", "message": "Sharing stopped", "retryable": false}),
        )?;
        return Ok(130);
    }
    if let Err(error) = result {
        if released.is_err() {
            eprintln!("{}", drain_release_error(&worker));
        }
        return Err(error);
    }
    released.map_err(|_| drain_release_error(&worker))?;
    output.emit("result", json!({"share": share, "drained": true}))?;
    Ok(0)
}

fn drain_release_error(worker: &Worker) -> Error {
    let message = worker.last_lease_expiry().map_or_else(
        || "Could not confirm worker lease release".to_owned(),
        |expires_at| {
            format!("Could not confirm worker lease release. Last confirmed expiry {expires_at}")
        },
    );
    Error::new(1, "lease_release_unconfirmed", message)
}

fn parallel_limit(home: &Dir, requested: Option<NonZeroU32>) -> Result<usize> {
    let file = "settings.json";
    let count = if let Some(requested) = requested {
        requested.get()
    } else if home.stat(file)?.is_some() {
        let saved = home.json(file)?;
        return saved["max_parallel"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .and_then(NonZeroU32::new)
            .map(|value| value.get() as usize)
            .ok_or_else(|| Error::local("The saved parallel job limit is invalid"));
    } else {
        2
    };
    home.write_json(file, &json!({"max_parallel": count}))?;
    Ok(count as usize)
}

fn project_binding(session: &Session, project: &Dir) -> Result<Option<Value>> {
    if project.stat("project.json")?.is_none() {
        return Ok(None);
    }
    let binding = project.json("project.json")?;
    if binding["schema_version"] != 1
        || !binding["share"].as_str().is_some_and(local::share_ref)
        || !binding.as_object().is_some_and(|object| object.len() == 5)
    {
        return Err(Error::local("The saved project binding is invalid"));
    }
    if binding["service"] != session.transport.origin || binding["owner_id"] != session.user_id {
        return Err(Error::binding_mismatch(
            "The project is bound to another deployment or account",
            &binding,
            "owner_id",
        ));
    }
    Ok(Some(binding))
}

fn prepare_binding(session: &Session, project: &Dir) -> Result<(Value, Dir)> {
    if let Some(binding) = project_binding(session, project)? {
        let workers = Dir::open(&session.state_dir, false)?.child("workers")?;
        let path = workers.child(required_id(&binding, "worker_id")?)?;
        if path.json("binding.json")? != binding {
            return Err(Error::local(
                "The saved project binding does not match this host's worker state",
            ));
        }
        session.verify()?;
        return Ok((binding, path));
    }
    session.verify()?;
    let workers = Dir::open(&session.state_dir, true)?.ensure("workers")?;
    let worker_id = local::unique();
    let mut random = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let share = format!("sh_{}", local::encode_hex(&random));
    let binding = json!({"schema_version": 1, "service": session.transport.origin, "owner_id": session.user_id,
        "worker_id": worker_id, "share": share});
    let path = workers.mkdir(&worker_id)?;
    path.write_json("binding.json", &binding)?;
    project.write_json("project.json", &binding)?;
    Ok((binding, path))
}

fn save_release(home: &Dir, version: &str, digest: &str) -> Result<()> {
    home.write_json(
        "active.json",
        &json!({"version_id": version, "digest": digest}),
    )
}

fn resume_release(
    session: &Session,
    home: &Dir,
    releases: &Dir,
    share: &str,
    version: &str,
) -> Result<(Release, Option<String>)> {
    let (release, key) = staged_registration(home, releases, version)?;
    let published = confirm_registration(session, share, &release.candidate(), &key)?;
    if published["version_id"] != version {
        return Err(Error::local(
            "The recorded release is not the active version",
        ));
    }
    if home.stat("active.json")?.is_none() {
        // M1 saved the exact registration and key without a separate version record.
        save_release(home, version, &release.digest)?;
    }
    let trial_id = published["trial_id"].as_str().map(str::to_owned);
    Ok((release, trial_id))
}

fn staged_registration(home: &Dir, releases: &Dir, version: &str) -> Result<(Release, String)> {
    let registration = home.json("registration.json")?;
    let candidate = &registration["request"];
    let digest = required_string(candidate, "digest")?;
    let key = required_id(&registration, "idempotency_key")?;
    if home.stat("active.json")?.is_some() {
        let recorded = home.json("active.json")?;
        if recorded["version_id"] != version || recorded["digest"] != digest {
            return Err(Error::local(
                "The active version differs from the saved registration",
            ));
        }
    }
    let release = Release::open(releases, digest)?;
    if release.candidate() != *candidate {
        return Err(Error::local(
            "The staged bytes differ from the saved registration",
        ));
    }
    Ok((release, key.to_owned()))
}

fn confirm_registration(
    session: &Session,
    share: &str,
    candidate: &Value,
    key: &str,
) -> Result<Value> {
    let published = session
        .request(Method::POST, &format!("/shares/{share}/versions"))
        .key(key)
        .value(candidate)?
        .json(&[201])?;
    required_id(&published, "version_id")?;
    let valid_trial = if candidate["smoke_test"] == true {
        required_id(&published, "trial_id").is_ok()
    } else {
        published.get("trial_id") == Some(&Value::Null)
    };
    if published["share"] != share || published["digest"] != candidate["digest"] || !valid_trial {
        return Err(Error::local(
            "The registered candidate differs from the staged release",
        ));
    }
    Ok(published)
}

fn report_candidate_error(output: &Output, mut error: Error, share: &str) -> Result<()> {
    if output.json {
        let mut details = error.details.as_object().cloned().unwrap_or_default();
        details.insert("share".to_owned(), json!(share));
        *error.details = Value::Object(details);
        output.emit("candidate_error", error.data())
    } else {
        eprintln!("Share {share} is active under its saved name. {error}");
        Ok(())
    }
}

fn saved_key(home: &Dir, name: &str, body: &Value) -> Result<String> {
    if home.stat(name)?.is_some() {
        let previous = home.json(name)?;
        if previous["request"] == *body {
            return Ok(required_id(&previous, "idempotency_key")?.to_owned());
        }
    }
    let key = local::unique();
    home.write_json(name, &json!({"idempotency_key": key, "request": body}))?;
    Ok(key)
}

fn assignment_snapshot(
    worker: &Worker,
    mut visit: impl FnMut(&Value) -> Result<()>,
) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut path = "/worker/assignments".to_owned();
    loop {
        let page = worker.inspect_transfer(&path)?;
        let items = page["items"]
            .as_array()
            .ok_or_else(|| Error::invalid("Invalid assignment page"))?;
        for item in items {
            let id = required_id(&item["run"], "run_id")?;
            if !ids.insert(id.to_owned()) {
                return Err(Error::invalid("Repeated assignment while reconciling"));
            }
            visit(item)?;
        }
        if page["next_cursor"].is_null() {
            return Ok(ids);
        }
        let cursor = required_string(&page, "next_cursor")?;
        if !seen.insert(cursor.to_owned()) {
            return Err(Error::invalid("Repeated assignment page cursor"));
        }
        path = net::with_cursor("/worker/assignments", cursor)?;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutionSource {
    FreshClaim,
    PrelaunchRefusal,
    BoundJournal,
}

#[derive(Default)]
struct RecoveredJobs {
    resumable: Vec<(Value, ExecutionSource)>,
    unsettled: BTreeMap<String, String>,
    expired_unsettled: Option<String>,
    unproven_slots: usize,
}

#[derive(Clone, Copy)]
struct UnprovenExecution {
    occupies_slot: bool,
    delivered: bool,
}

impl RecoveredJobs {
    fn retain_expired_unproven(&mut self, run_id: &str, state: UnprovenExecution) {
        if !state.delivered {
            self.record_unsettled_expiry(run_id);
        }
        self.report_unproven(run_id, state);
    }

    fn record_unsettled_expiry(&mut self, run_id: &str) {
        self.expired_unsettled
            .get_or_insert_with(|| run_id.to_owned());
    }

    fn retain_unproven(&mut self, assignment: &Value, state: UnprovenExecution) -> Result<()> {
        let run_id = required_id(&assignment["run"], "run_id")?;
        self.report_unproven(run_id, state);
        if !state.delivered {
            let assignment_id = required_id(assignment, "assignment_id")?;
            self.unsettled
                .insert(run_id.to_owned(), assignment_id.to_owned());
        }
        Ok(())
    }

    fn report_unproven(&mut self, run_id: &str, state: UnprovenExecution) {
        if state.occupies_slot {
            self.unproven_slots += 1;
            eprintln!(
                "Run {run_id} is unknown. Its original launch needs independent evidence before recovery."
            );
        } else if !state.delivered {
            eprintln!(
                "Run {run_id} has a recorded terminal outcome. Delivery is waiting for its original execution evidence."
            );
        }
    }
}

impl UnprovenExecution {
    fn record(self, assignment: &Value) -> Value {
        json!({
            "run_id": assignment["run"]["run_id"],
            "assignment_id": assignment["assignment_id"],
            "version_id": assignment["run"]["version_id"],
            "digest": assignment["digest"],
            "occupies_slot": self.occupies_slot,
            "delivered": self.delivered,
        })
    }

    fn read(job: &Dir) -> Result<Option<(Value, Self)>> {
        if job.stat(UNPROVEN_EXECUTION)?.is_none() {
            return Ok(None);
        }
        let stored = job.live_json(UNPROVEN_EXECUTION)?;
        let state = Self {
            occupies_slot: stored["occupies_slot"]
                .as_bool()
                .ok_or_else(Error::corruption)?,
            delivered: stored["delivered"]
                .as_bool()
                .ok_or_else(Error::corruption)?,
        };
        if state.occupies_slot && state.delivered {
            return Err(Error::corruption());
        }
        Ok(Some((stored, state)))
    }

    fn load(job: &Dir, assignment: &Value) -> Result<Option<Self>> {
        let Some((stored, state)) = Self::read(job)? else {
            return Ok(None);
        };
        if stored != state.record(assignment) {
            return Err(Error::corruption());
        }
        Ok(Some(state))
    }

    fn save(job: &Dir, assignment: &Value) -> Result<Self> {
        let state = Self {
            occupies_slot: !execution_terminal(&assignment["run"]["state"]),
            delivered: delivered_assignment(assignment),
        };
        if let Some(previous) = Self::load(job, assignment)?
            && ((!previous.occupies_slot && state.occupies_slot)
                || (previous.delivered && !state.delivered))
        {
            return Err(Error::corruption());
        }
        job.write_json(UNPROVEN_EXECUTION, &state.record(assignment))?;
        Ok(state)
    }
}

fn recover(worker: &Worker, runs: &Dir) -> Result<RecoveredJobs> {
    let mut pending = RecoveredJobs::default();
    let ids = assignment_snapshot(worker, |assignment| {
        reconcile_recovered(worker, runs, &mut pending, assignment)
    })?;
    for id in runs.names()? {
        if !local::uuid(&id) {
            return Err(Error::local("Invalid worker run journal directory"));
        }
        if ids.contains(&id) {
            continue;
        }
        let job = runs.child(&id)?;
        if recovered_delivery_receipt(&job, &id)? {
            continue;
        }
        match worker.inspect_transfer(&format!("/worker/assignments/{id}")) {
            Ok(assignment) => {
                if assignment["run"]["run_id"] != id {
                    return Err(Error::corruption());
                }
                reconcile_recovered(worker, runs, &mut pending, &assignment)?;
            }
            Err(error) if authorized_run_expiry(&error) => {
                if job.stat("assignment.json")?.is_none() {
                    let (record, state) =
                        UnprovenExecution::read(&job)?.ok_or_else(Error::corruption)?;
                    if required_id(&record, "run_id")? != id {
                        return Err(Error::corruption());
                    }
                    pending.retain_expired_unproven(&id, state);
                    continue;
                }
                let journal =
                    job.json_bounded("assignment.json", data_tree::MAX_ASSIGNMENT_JSON_BYTES)?;
                if journal["run"]["run_id"] != id {
                    return Err(Error::corruption());
                }
                reconcile_expired_local_execution(&job, &journal, &worker.lease, &mut pending)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(pending)
}

fn local_unsettled_versions(runs: &Dir) -> Result<BTreeSet<String>> {
    let mut versions = BTreeSet::new();
    for run in runs.names()? {
        if !local::uuid(&run) {
            return Err(Error::local("Invalid worker run journal directory"));
        }
        let job = runs.child(&run)?;
        if job.stat("delivered.json")?.is_some() || job.stat("assignment.json")?.is_none() {
            continue;
        }
        let assignment =
            job.json_bounded("assignment.json", data_tree::MAX_ASSIGNMENT_JSON_BYTES)?;
        if let Some(version) = assignment["run"]["version_id"].as_str()
            && local::uuid(version)
        {
            versions.insert(version.to_owned());
        }
    }
    Ok(versions)
}

fn reconcile_recovered(
    worker: &Worker,
    runs: &Dir,
    pending: &mut RecoveredJobs,
    assignment: &Value,
) -> Result<()> {
    let run_id = required_id(&assignment["run"], "run_id")?;
    required_id(&assignment["run"], "version_id")?;
    required_id(assignment, "assignment_id")?;
    if assignment["run"]["version_id"] != assignment["submission"]["version_id"]
        || assignment["run"]["share"] != assignment["submission"]["share"]
    {
        return Err(Error::corruption());
    }
    let job = runs.ensure(run_id)?;
    let _lock = job.lock("assignment.lock")?;
    let has_journal = job.stat("assignment.json")?.is_some();
    if let Some(source) = recovery_source(&job, assignment, &worker.lease)? {
        check_retained_local_execution(&job, assignment, &worker.lease)?;
        record_observed_delivery(&job, assignment)?;
        pending.resumable.push((assignment.clone(), source));
        return Ok(());
    }

    // Quarantine before restoring a missing receipt so another interrupted
    // restart cannot mistake old execution files for proof bound to this receipt.
    let state = UnprovenExecution::save(&job, assignment)?;
    if !has_journal {
        job.write_json("assignment.json", assignment)?;
    }
    report_unproven(worker, assignment)?;
    pending.retain_unproven(assignment, state)
}

fn recovery_source(job: &Dir, assignment: &Value, lease: &str) -> Result<Option<ExecutionSource>> {
    if job.stat("assignment.json")?.is_none() {
        return Ok(None);
    }
    let receipt = job.json_bounded("assignment.json", data_tree::MAX_ASSIGNMENT_JSON_BYTES)?;
    check_same_assignment(&receipt, assignment)?;
    if UnprovenExecution::load(job, assignment)?.is_some() {
        return Ok(None);
    }
    if job.stat("launch.json")?.is_some() {
        let launch = job.live_json("launch.json")?;
        check_launch_identity(&launch, assignment)?;
        // A bound journal lets us wait safely, even when it cannot yet prove
        // a real start or outcome. It never lets us attempt another launch.
        return Ok(Some(ExecutionSource::BoundJournal));
    }
    if job.stat("prelaunch-refusal.json")?.is_some()
        && (!recovery_closed(assignment) || job.stat("execution")?.is_none())
        && saved_prelaunch_refusal(job, assignment, lease)
            .is_ok_and(|proof| check_prelaunch_revision(&proof, assignment).is_ok())
    {
        return Ok(Some(ExecutionSource::PrelaunchRefusal));
    }
    Ok(None)
}

fn report_unproven(worker: &Worker, assignment: &Value) -> Result<Option<Value>> {
    let state = &assignment["run"]["state"];
    if state == "unknown" || execution_terminal(state) || recovery_closed(assignment) {
        return Ok(None);
    }
    let run_id = required_id(&assignment["run"], "run_id")?;
    let endpoint = format!("/worker/assignments/{run_id}");
    match report(
        worker,
        &endpoint,
        assignment,
        "unknown",
        &assignment["run"]["started_at"],
        &Value::Null,
        false,
    ) {
        Ok(reported) => {
            check_same_assignment(assignment, &reported)?;
            Ok(Some(reported))
        }
        Err(error) if run_write_fenced(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn check_launch_identity(launch: &Value, assignment: &Value) -> Result<()> {
    if launch["schema_version"] != 1
        || launch["run_id"] != assignment["run"]["run_id"]
        || launch["assignment_id"] != assignment["assignment_id"]
        || launch["digest"] != assignment["digest"]
        || !matches!(
            launch["state"].as_str(),
            Some("intent" | "spawning" | "running" | "succeeded" | "failed" | "cancelled")
        )
    {
        return Err(Error::local(
            "The launch journal does not match the assignment",
        ));
    }
    Ok(())
}

fn bound_launch_ready(job: &Dir, launch: &Value, assignment: &Value) -> Result<bool> {
    check_launch_identity(launch, assignment)?;
    if execution_terminal(&launch["state"]) {
        let finished_at = required_string(launch, "finished_at")?;
        OffsetDateTime::parse(finished_at, &Rfc3339).map_err(|_| Error::corruption())?;
        return Ok(true);
    }
    matched_live_supervisor(job, launch)
}

fn local_lock_identity(stat: &Stat) -> Value {
    json!({"device": stat.st_dev, "inode": stat.st_ino, "changed_at": [stat.st_ctime, stat.st_ctime_nsec]})
}

fn matched_live_supervisor(job: &Dir, launch: &Value) -> Result<bool> {
    if !matches!(launch["state"].as_str(), Some("spawning" | "running")) {
        return Ok(false);
    }
    protected_lock_is_held(job, SUPERVISOR_LOCK, &launch["supervisor_lock"])
}

fn protected_lock_is_held(job: &Dir, name: &str, expected: &Value) -> Result<bool> {
    let Some(visible) = job.stat(name)? else {
        return Ok(false);
    };
    if !local::regular(&visible)
        || visible.st_uid != rustix::process::geteuid().as_raw()
        || visible.st_mode & 0o7777 != 0o600
        || local_lock_identity(&visible) != *expected
    {
        return Ok(false);
    }
    let file = job.open_lock(name)?;
    let opened = fstat(&file).map_err(io::Error::from)?;
    if local_lock_identity(&opened) != *expected {
        return Ok(false);
    }
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(false),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(job
            .stat(name)?
            .is_some_and(|visible| local_lock_identity(&visible) == *expected)),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

enum ClaimReply {
    Deferred,
    Empty,
    Assigned(Value),
}

fn claim(worker: &Worker, key: &str, shutdown: &Shutdown, draining: bool) -> Result<ClaimReply> {
    let request = worker
        .transfer_request(Method::POST, "/worker/claim")?
        .key(key);
    shutdown.check()?;
    if !draining && shutdown.draining() {
        return Ok(ClaimReply::Deferred);
    }
    let (status, assignment) =
        request.transfer_status_json(&[200, 204], data_tree::MAX_ASSIGNMENT_JSON_BYTES)?;
    if status == StatusCode::NO_CONTENT {
        return Ok(ClaimReply::Empty);
    }
    required_id(&assignment, "assignment_id")?;
    Ok(ClaimReply::Assigned(assignment))
}

fn retire_claim(home: &Dir) -> Result<()> {
    home.remove_file("claim.json")?;
    home.sync()
}

fn delivered_assignment(assignment: &Value) -> bool {
    let run = &assignment["run"];
    execution_terminal(&run["state"]) && run["logs_closed"] == true && run["result"].is_object()
}

fn unfinished_drain(assignment: &Value) -> Error {
    let run = assignment["run"]["run_id"].as_str().unwrap_or_default();
    Error::new(
        1,
        "drain_unsettled",
        format!("Run {run} recovery closed before delivery settled"),
    )
}

fn expired_unsettled_drain(run_id: &str) -> Error {
    Error::new(
        1,
        "drain_unsettled",
        format!("Run {run_id} expired before this worker verified its delivery"),
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UnlistedDelivery {
    Pending,
    Confirmed,
    Expired,
}

fn unlisted_delivery(
    job: &Dir,
    run_id: &str,
    assignment_id: &str,
    inspect: impl FnOnce() -> Result<Value>,
) -> Result<UnlistedDelivery> {
    let acknowledged = || acknowledged_delivery(job, run_id, assignment_id);
    if acknowledged()? {
        return Ok(UnlistedDelivery::Confirmed);
    }
    let assignment = match inspect() {
        Err(error) if authorized_run_expiry(&error) => {
            return if acknowledged()? {
                Ok(UnlistedDelivery::Confirmed)
            } else {
                Ok(UnlistedDelivery::Expired)
            };
        }
        Err(error) if error.retryable() => return Ok(UnlistedDelivery::Pending),
        result => result?,
    };
    let journal = job.json_bounded("assignment.json", data_tree::MAX_ASSIGNMENT_JSON_BYTES)?;
    if journal["run"]["run_id"] != run_id || journal["assignment_id"] != assignment_id {
        return Err(Error::corruption());
    }
    check_same_assignment(&journal, &assignment)?;
    if record_observed_delivery(job, &assignment)? {
        return Ok(UnlistedDelivery::Confirmed);
    }
    if recovery_closed(&assignment) {
        return Err(unfinished_drain(&assignment));
    }
    Ok(UnlistedDelivery::Pending)
}

fn reconcile_unlisted_delivery(
    runs: &Dir,
    assignments: &BTreeSet<String>,
    unconfirmed: &mut BTreeMap<String, String>,
    mut inspect: impl FnMut(&str) -> Result<Value>,
) -> Result<()> {
    let mut delivered = Vec::new();
    for (run_id, assignment_id) in unconfirmed
        .iter()
        .filter(|(id, _)| !assignments.contains(*id))
    {
        let job = runs.child(run_id)?;
        match unlisted_delivery(&job, run_id, assignment_id, || inspect(run_id))? {
            UnlistedDelivery::Pending => {}
            UnlistedDelivery::Confirmed => delivered.push(run_id.clone()),
            UnlistedDelivery::Expired => return Err(expired_unsettled_drain(run_id)),
        }
    }
    for run_id in delivered {
        unconfirmed.remove(&run_id);
    }
    Ok(())
}

fn record_observed_delivery(job: &Dir, assignment: &Value) -> Result<bool> {
    if !delivered_assignment(assignment) {
        return Ok(false);
    }
    let run_id = required_id(&assignment["run"], "run_id")?;
    let assignment_id = required_id(assignment, "assignment_id")?;
    let prepared = prepared_result(job)?;
    check_committed_result(&assignment["run"]["result"], prepared.as_ref())?;
    // A receipt lets restart skip the job. Keep local reconciliation pending
    // while only the service's delivery is verified.
    if job.stat("launch.json")?.is_some() {
        let launch = job.live_json("launch.json")?;
        if execution_terminal(&launch["state"]) {
            bound_launch_ready(job, &launch, assignment)?;
            check_terminal_outcome(&launch, assignment)?;
            write_delivery_receipt(job, run_id, assignment_id)?;
        }
    }
    Ok(true)
}

fn write_delivery_receipt(job: &Dir, run_id: &str, assignment_id: &str) -> Result<()> {
    job.write_json(
        "delivered.json",
        &json!({"run_id": run_id, "assignment_id": assignment_id}),
    )
}

fn acknowledged_delivery(job: &Dir, run_id: &str, assignment_id: &str) -> Result<bool> {
    if job.stat("delivered.json")?.is_none() {
        return Ok(false);
    }
    let receipt = job.live_json_bounded("delivered.json", 512)?;
    Ok(receipt["run_id"] == run_id && receipt["assignment_id"] == assignment_id)
}

fn execution_terminal(state: &Value) -> bool {
    matches!(state.as_str(), Some("succeeded" | "failed" | "cancelled"))
}

fn check_terminal_outcome(launch: &Value, assignment: &Value) -> Result<()> {
    let confirmed = &assignment["run"]["state"];
    if execution_terminal(&launch["state"])
        && execution_terminal(confirmed)
        && launch["state"] != *confirmed
    {
        return Err(Error::local(
            "The terminal journal conflicts with the confirmed outcome",
        ));
    }
    Ok(())
}

fn check_retained_local_execution(job: &Dir, assignment: &Value, lease: &str) -> Result<()> {
    if recovery_closed(assignment)
        && !execution_terminal(&assignment["run"]["state"])
        && job.stat("launch.json")?.is_none()
    {
        let refusal = unstarted_refusal(job, assignment, lease)?.ok_or_else(invalid_prelaunch)?;
        check_prelaunch_revision(&refusal, assignment)?;
    }
    Ok(())
}

fn recovered_delivery_receipt(job: &Dir, run_id: &str) -> Result<bool> {
    if job.stat("delivered.json")?.is_none() || job.stat("assignment.json")?.is_none() {
        return Ok(false);
    }
    let assignment = job.json_bounded("assignment.json", data_tree::MAX_ASSIGNMENT_JSON_BYTES)?;
    if assignment["run"]["run_id"] != run_id {
        return Err(Error::corruption());
    }
    acknowledged_delivery(job, run_id, required_id(&assignment, "assignment_id")?)
}

fn reconcile_expired_local_execution(
    job: &Dir,
    assignment: &Value,
    lease: &str,
    pending: &mut RecoveredJobs,
) -> Result<()> {
    let run_id = required_id(&assignment["run"], "run_id")?;
    if let Some(state) = UnprovenExecution::load(job, assignment)? {
        pending.retain_expired_unproven(run_id, state);
        return Ok(());
    }

    if job.stat("launch.json")?.is_some() {
        let launch = job.live_json("launch.json")?;
        let assignment_id = required_id(assignment, "assignment_id")?;
        let digest = required_string(assignment, "digest")?;
        if launch["schema_version"] == 1
            && execution_terminal(&launch["state"])
            && launch["run_id"] == run_id
            && launch["assignment_id"] == assignment_id
            && launch["digest"] == digest
            && launch["finished_at"]
                .as_str()
                .is_some_and(|value| OffsetDateTime::parse(value, &Rfc3339).is_ok())
        {
            // Terminal host evidence frees the slot. Only an authenticated
            // delivery observation or the bound receipt settles the drain.
            if !delivered_assignment(assignment) || assignment["run"]["state"] != launch["state"] {
                pending.record_unsettled_expiry(run_id);
            }
            return Ok(());
        }
    } else if unstarted_refusal(job, assignment, lease)?.is_some() {
        check_before_first_launch(assignment)?;
        pending.record_unsettled_expiry(run_id);
        return Ok(());
    }

    let state = UnprovenExecution::save(job, assignment)?;
    pending.retain_expired_unproven(run_id, state);
    Ok(())
}

fn recovery_closed(assignment: &Value) -> bool {
    assignment["run"]["recovery"]["closed_at"].is_string()
}

fn authorized_run_expiry(error: &Error) -> bool {
    error.http_status == Some(410) && error.code == "run_expired" && error.rejects_operation()
}

fn run_write_fenced(error: &Error) -> bool {
    error.code == "recovery_closed" || authorized_run_expiry(error)
}

fn invalid_prelaunch() -> Error {
    Error::local("No matching prelaunch evidence for the original assignment")
}

fn prelaunch_refusal(job: &Dir, assignment: &Value, lease: &str) -> Result<Value> {
    let claim = job.stat("assignment.json")?.ok_or_else(Error::corruption)?;
    Ok(json!({
        "share": assignment["run"]["share"], "lease_id": lease,
        "run_id": assignment["run"]["run_id"], "assignment_id": assignment["assignment_id"],
        "digest": assignment["digest"], "claim_device": claim.st_dev, "claim_inode": claim.st_ino,
        "claim_changed_at": [claim.st_ctime, claim.st_ctime_nsec],
    }))
}

fn saved_prelaunch_refusal(job: &Dir, assignment: &Value, lease: &str) -> Result<Value> {
    let saved = job.json("prelaunch-refusal.json")?;
    let predecessor = required_id(&saved, "lease_id")?;
    let mut expected = prelaunch_refusal(job, assignment, predecessor)?;
    if saved.get("queued_revision").is_some() {
        expected["queued_revision"] = json!(required_number(&saved, "queued_revision")?);
    }
    if saved != expected || predecessor == lease {
        return Err(invalid_prelaunch());
    }
    Ok(saved)
}

fn unstarted_refusal(job: &Dir, assignment: &Value, lease: &str) -> Result<Option<Value>> {
    if job.stat("prelaunch-refusal.json")?.is_none() || job.stat("execution")?.is_some() {
        return Ok(None);
    }
    saved_prelaunch_refusal(job, assignment, lease).map(Some)
}

fn check_before_first_launch(assignment: &Value) -> Result<()> {
    if recovery_closed(assignment) {
        return Err(Error::new(1, "recovery_closed", "Run recovery is closed"));
    }
    check_unstarted(assignment)
}

fn check_unstarted(assignment: &Value) -> Result<()> {
    let run = &assignment["run"];
    if !matches!(run["state"].as_str(), Some("queued" | "unknown"))
        || !run["started_at"].is_null()
        || !run["finished_at"].is_null()
    {
        return Err(invalid_prelaunch());
    }
    Ok(())
}

fn check_prelaunch_revision(refusal: &Value, assignment: &Value) -> Result<u64> {
    check_unstarted(assignment)?;
    let recorded = if refusal.get("queued_revision").is_some() {
        required_number(refusal, "queued_revision")?
    } else {
        0
    };
    let current = required_number(assignment, "revision")?;
    // At most the last saved attempt can still be uncommitted. The service
    // must verify any nonzero revision against its exact historical report.
    if current > recorded || recorded - current > 1 {
        return Err(invalid_prelaunch());
    }
    Ok(current)
}

struct RunProgress {
    occupied: AtomicBool,
    settling: AtomicBool,
}

struct RunTask<'scope> {
    run_id: String,
    version_id: String,
    assignment_id: String,
    delivery: UnlistedDelivery,
    progress: Arc<RunProgress>,
    thread: thread::ScopedJoinHandle<'scope, Result<bool>>,
}

impl RunTask<'_> {
    fn check_unlisted_delivery(
        &mut self,
        job: &Dir,
        inspect: impl FnOnce(&str) -> Result<Value>,
    ) -> Result<()> {
        self.delivery = unlisted_delivery(job, &self.run_id, &self.assignment_id, || {
            inspect(&self.run_id)
        })?;
        if self.delivery == UnlistedDelivery::Expired
            && !self.progress.settling.load(Ordering::Acquire)
        {
            return Err(expired_unsettled_drain(&self.run_id));
        }
        Ok(())
    }

    fn finish(
        self,
        runs: &Dir,
        unconfirmed: &mut BTreeMap<String, String>,
        unproven_slots: &mut usize,
    ) -> Result<()> {
        if self
            .thread
            .join()
            .map_err(|_| Error::local("A run task stopped unexpectedly"))??
        {
            return Ok(());
        }
        if self.delivery == UnlistedDelivery::Expired {
            return Err(expired_unsettled_drain(&self.run_id));
        }
        if self.progress.occupied.load(Ordering::Acquire)
            && runs
                .child(&self.run_id)?
                .stat(UNPROVEN_EXECUTION)?
                .is_some()
        {
            *unproven_slots = unproven_slots.saturating_add(1);
        }
        if self.delivery == UnlistedDelivery::Pending {
            unconfirmed.insert(self.run_id, self.assignment_id);
        }
        Ok(())
    }
}

struct ExecutionContext<'a> {
    worker: &'a Worker,
    runs: &'a Dir,
    releases: Arc<Mutex<BTreeMap<String, Arc<Release>>>>,
    share: &'a str,
    interrupted: Arc<AtomicBool>,
    authority: Arc<AtomicBool>,
}

impl ExecutionContext<'_> {
    fn run_jobs(
        &self,
        home: &Dir,
        recovered: RecoveredJobs,
        limit: usize,
        shutdown: &Shutdown,
        output: &Output,
        state: &mut ServeState<'_>,
    ) -> Result<()> {
        thread::scope(|scope| {
            let start = |assignment: Value, source: ExecutionSource| -> Result<RunTask<'_>> {
                let run_id = required_id(&assignment["run"], "run_id")?.to_owned();
                let version_id = required_id(&assignment["run"], "version_id")?.to_owned();
                let assignment_id = required_id(&assignment, "assignment_id")?.to_owned();
                let release = self
                    .releases
                    .lock()
                    .map_err(|_| Error::local("Could not read the staged releases"))?
                    .get(&version_id)
                    .cloned()
                    .ok_or_else(|| {
                        Error::local("The assignment is pinned to an unavailable staged release")
                    })?;
                let job = self.journal(&assignment, &release)?;
                if source == ExecutionSource::FreshClaim {
                    // A second claim can use a new key after the assignment is durable.
                    retire_claim(home)?;
                }
                let progress = Arc::new(RunProgress {
                    occupied: AtomicBool::new(!execution_terminal(&assignment["run"]["state"])),
                    settling: AtomicBool::new(false),
                });
                let executing = Arc::clone(&progress);
                let thread = thread::Builder::new().spawn_scoped(scope, move || {
                    self.execute(&job, assignment, release, &executing, source)
                })?;
                Ok(RunTask {
                    run_id,
                    version_id,
                    assignment_id,
                    delivery: UnlistedDelivery::Pending,
                    progress,
                    thread,
                })
            };
            let mut tasks = Vec::new();
            let result = (|| {
                for (assignment, source) in recovered.resumable {
                    let version_id = required_id(&assignment["run"], "version_id")?;
                    let present = self
                        .releases
                        .lock()
                        .map_err(|_| Error::local("Could not read the staged releases"))?
                        .contains_key(version_id);
                    if !present {
                        eprintln!(
                            "Run {} is waiting for its pinned staged release.",
                            required_id(&assignment["run"], "run_id")?
                        );
                        continue;
                    }
                    tasks.push(start(assignment, source)?);
                }
                let mut draining = false;
                let mut queue_empty = false;
                let mut post_cutoff_poll = false;
                let mut in_flight = None::<Receiver<Result<ClaimReply>>>;
                let mut unavailable_reported = false;
                let mut deliveries_reported = false;
                let mut unconfirmed = recovered.unsettled;
                let mut unproven_slots = recovered.unproven_slots;
                let mut next_snapshot = Instant::now();
                let mut claim_delay = Duration::from_millis(250);
                loop {
                    shutdown.check()?;
                    if !self.authority.load(Ordering::Acquire) {
                        return Err(Error::local("The live worker lease could not be renewed"));
                    }
                    self.worker.validity()?;
                    if shutdown.draining() && !draining {
                        if state.lease_ready {
                            let mut delay = Duration::from_millis(250);
                            loop {
                                match self.worker.begin_drain() {
                                    Err(error) if error.retryable() => {
                                        wait_to_retry(self.worker, &mut delay, &error, || false)?;
                                    }
                                    result => {
                                        result?;
                                        break;
                                    }
                                }
                            }
                            shutdown.check()?;
                            output.emit(
                                "availability",
                                json!({"share": self.share, "online": false}),
                            )?;
                        } else {
                            queue_empty = true;
                        }
                        draining = true;
                        if let Some(run_id) = &recovered.expired_unsettled {
                            return Err(expired_unsettled_drain(run_id));
                        }
                    }

                    while let Some(index) = tasks.iter().position(|task| task.thread.is_finished())
                    {
                        tasks.swap_remove(index).finish(
                            self.runs,
                            &mut unconfirmed,
                            &mut unproven_slots,
                        )?;
                    }

                    if let Some(reply) = in_flight.as_ref() {
                        match reply.try_recv() {
                            Ok(result) => {
                                in_flight = None;
                                match result {
                                    Ok(ClaimReply::Assigned(assignment)) => {
                                        tasks.push(start(assignment, ExecutionSource::FreshClaim)?);
                                        claim_delay = Duration::from_millis(250);
                                        unavailable_reported = false;
                                    }
                                    Ok(ClaimReply::Empty) => {
                                        retire_claim(home)?;
                                        queue_empty = draining && post_cutoff_poll;
                                        claim_delay = Duration::from_millis(250);
                                    }
                                    Ok(ClaimReply::Deferred) => post_cutoff_poll = false,
                                    Err(error) if draining && error.code == "share_offline" => {
                                        retire_claim(home)?;
                                        if !unavailable_reported {
                                            eprintln!(
                                                "Drain is waiting for accepted runs with unavailable releases"
                                            );
                                            unavailable_reported = true;
                                        }
                                        wait_to_retry(
                                            self.worker,
                                            &mut claim_delay,
                                            &error,
                                            || false,
                                        )?;
                                    }
                                    Err(error) if error.retryable() => {
                                        // Resolve this key before making another fresh poll.
                                        post_cutoff_poll = false;
                                        wait_to_retry(
                                            self.worker,
                                            &mut claim_delay,
                                            &error,
                                            || shutdown.draining() && !draining,
                                        )?;
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                            Err(mpsc::TryRecvError::Empty) => {}
                            Err(mpsc::TryRecvError::Disconnected) => return Err(Error::network()),
                        }
                    }

                    if let Some(receiver) = state.trial.as_ref() {
                        match receiver.try_recv() {
                            Ok(result) => {
                                state.trial = None;
                                match result {
                                    Ok(attestation) => {
                                        if let Some(pending) = state.pending.as_mut() {
                                            pending.attestation = Some(attestation);
                                        }
                                    }
                                    Err(error) => {
                                        if shutdown.interrupted() || error.code == "interrupted" {
                                            return Err(error);
                                        }
                                        let first = state.active_version.is_none();
                                        state.pending = None;
                                        if first {
                                            return Err(error);
                                        }
                                        report_candidate_error(output, error, self.share)?;
                                    }
                                }
                            }
                            Err(mpsc::TryRecvError::Empty) => {}
                            Err(mpsc::TryRecvError::Disconnected) => {
                                return Err(Error::network());
                            }
                        }
                    }

                    if state
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.attestation.is_some())
                    {
                        let _ = state.activate_pending(self.worker, shutdown, output)?;
                    }

                    let occupied = unproven_slots.saturating_add(
                        tasks
                            .iter()
                            .filter(|task| task.progress.occupied.load(Ordering::Acquire))
                            .count(),
                    );
                    let mut trial_occupied = usize::from(state.trial.is_some());
                    let mut trial_started = false;
                    if !shutdown.draining()
                        && state.trial.is_none()
                        && state
                            .pending
                            .as_ref()
                            .is_some_and(|pending| pending.attestation.is_none())
                        && occupied < limit
                    {
                        let pending = state
                            .pending
                            .as_ref()
                            .expect("trial candidate was checked above");
                        let trial_id = pending.trial_id.clone().ok_or_else(|| {
                            Error::local("A required smoke trial has no reserved identity")
                        })?;
                        let release = Arc::clone(&pending.release);
                        let (send, receive) = mpsc::channel();
                        let home_path = home.path.clone();
                        let worker = self.worker.clone();
                        let authority = Arc::clone(&self.authority);
                        let interrupted = Arc::clone(&self.interrupted);
                        state.trial = Some(receive);
                        if thread::Builder::new()
                            .spawn(move || {
                                let result = run_smoke_trial_task(
                                    home_path,
                                    release,
                                    trial_id,
                                    Some(worker),
                                    authority,
                                    interrupted,
                                );
                                let _ = send.send(result);
                            })
                            .is_err()
                        {
                            state.trial = None;
                            return Err(Error::local("Could not start the staged smoke trial"));
                        }
                        trial_occupied = 1;
                        trial_started = true;
                    }

                    let mut task_versions: BTreeSet<String> =
                        tasks.iter().map(|task| task.version_id.clone()).collect();
                    task_versions.extend(local_unsettled_versions(self.runs)?);
                    if !shutdown.draining() && Instant::now() >= state.next_maintenance {
                        state.next_maintenance = Instant::now() + Duration::from_secs(1);
                        state.maintain(self.worker, shutdown, output, &task_versions)?;
                    }

                    if draining && Instant::now() >= next_snapshot {
                        let snapshot = assignment_snapshot(self.worker, |assignment| {
                            if recovery_closed(assignment) && !delivered_assignment(assignment) {
                                return Err(unfinished_drain(assignment));
                            }
                            Ok(())
                        });
                        next_snapshot = Instant::now() + Duration::from_millis(500);
                        match snapshot {
                            Ok(assignments) => {
                                // Expired runs disappear even when their local tasks
                                // still await execution evidence and occupy a slot.
                                let inspect = |run: &str| {
                                    self.worker
                                        .inspect_transfer(&format!("/worker/assignments/{run}"))
                                };
                                for task in tasks.iter_mut().filter(|task| {
                                    task.delivery == UnlistedDelivery::Pending
                                        && !assignments.contains(&task.run_id)
                                }) {
                                    let job = self.runs.child(&task.run_id)?;
                                    task.check_unlisted_delivery(&job, inspect)?;
                                }
                                reconcile_unlisted_delivery(
                                    self.runs,
                                    &assignments,
                                    &mut unconfirmed,
                                    inspect,
                                )?;
                                if queue_empty
                                    && assignments.is_empty()
                                    && tasks.is_empty()
                                    && unconfirmed.is_empty()
                                    && state.trial.is_none()
                                {
                                    self.worker.transfer_authority().check()?;
                                    return Ok(());
                                }
                                if queue_empty && !deliveries_reported {
                                    eprintln!(
                                        "Drain is waiting for accepted run execution and delivery"
                                    );
                                    deliveries_reported = true;
                                }
                            }
                            Err(error) if error.retryable() => {}
                            Err(error) => return Err(error),
                        }
                    }

                    if !queue_empty
                        && state.lease_ready
                        && in_flight.is_none()
                        && occupied.saturating_add(trial_occupied) < limit
                        && (!shutdown.draining() || draining)
                        && !trial_started
                    {
                        if home.stat("claim.json")?.is_none() {
                            post_cutoff_poll = draining;
                        }
                        let key =
                            saved_key(home, "claim.json", &json!({"lease_id": self.worker.lease}))?;
                        let (send, reply) = mpsc::sync_channel(1);
                        scope.spawn(move || {
                            let _ = send.send(claim(self.worker, &key, shutdown, draining));
                        });
                        // This logical poll reserves the only slot not already held by a task.
                        in_flight = Some(reply);
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            })();
            if result.is_err() {
                self.authority.store(false, Ordering::Release);
            }
            result
        })
    }

    fn journal(&self, original: &Value, release: &Release) -> Result<Dir> {
        let run_id = required_id(&original["run"], "run_id")?;
        let version_id = required_id(&original["run"], "version_id")?;
        let assignment_id = required_id(original, "assignment_id")?;
        if original["digest"] != release.digest
            || original["run"]["version_id"] != version_id
            || original["run"]["share"] != self.share
            || original["submission"]["share"] != self.share
            || original["submission"]["version_id"] != version_id
        {
            return Err(Error::local(
                "Assignment does not match the pinned executable and input contract",
            ));
        }
        let job = self.runs.ensure(run_id)?;
        let _lock = job.lock("assignment.lock")?;
        if job.stat("assignment.json")?.is_none() {
            job.write_json("assignment.json", original)?;
        } else {
            let existing =
                job.json_bounded("assignment.json", data_tree::MAX_ASSIGNMENT_JSON_BYTES)?;
            if existing["assignment_id"] != assignment_id
                || existing["submission"] != original["submission"]
                || existing["digest"] != original["digest"]
            {
                return Err(Error::local(
                    "The assignment differs from the durable local journal",
                ));
            }
        }
        Ok(job)
    }

    fn recheck_prelaunch(
        &self,
        job: &Dir,
        endpoint: &str,
        previous: &Value,
        refusal: Option<&mut Value>,
    ) -> Result<(Value, Validity)> {
        let checked = self.worker.validity()?;
        let mut current = self.worker.inspect(endpoint)?;
        check_same_assignment(previous, &current)?;
        check_before_first_launch(&current)?;
        if let Some(refusal) = refusal {
            let revision = check_prelaunch_revision(refusal, &current)?;
            if revision != 0 {
                let body = queued_prelaunch_report(revision);
                let replay = send_execution_report(self.worker, endpoint, &body)?;
                check_same_assignment(&current, &replay)?;
                check_before_first_launch(&replay)?;
                if check_prelaunch_revision(refusal, &replay)? != revision {
                    return Err(invalid_prelaunch());
                }
                current = replay;
            }
            if current["run"]["state"] == "unknown" {
                let next = next_execution_revision(&current)?;
                // This revision determines the exact queued request for this
                // bound refusal. An interrupted reply can be replayed by a new lease.
                refusal["queued_revision"] = json!(next);
                job.write_json("prelaunch-refusal.json", refusal)?;
                let body = queued_prelaunch_report(next);
                current = send_execution_report(self.worker, endpoint, &body)?;
                check_same_assignment(previous, &current)?;
                check_before_first_launch(&current)?;
                if current["revision"] != next || current["run"]["state"] != "queued" {
                    return Err(invalid_prelaunch());
                }
            }
        } else if current["run"]["state"] != "queued" {
            return Err(invalid_prelaunch());
        }
        Ok((current, checked))
    }

    fn execute(
        &self,
        job: &Dir,
        original: Value,
        release: Arc<Release>,
        progress: &RunProgress,
        source: ExecutionSource,
    ) -> Result<bool> {
        let run_id = required_id(&original["run"], "run_id")?.to_owned();
        let assignment_id = required_id(&original, "assignment_id")?.to_owned();
        let next_log = required_number(&original, "next_offset")?;
        let logs_closed = original["run"]["logs_closed"] == true || recovery_closed(&original);
        let _lock = job.lock("assignment.lock")?;
        let logging = log_spool::Delivery::default();
        if source != ExecutionSource::BoundJournal {
            logging.confirm_source();
        }
        thread::scope(|scope| {
            let logs =
                scope.spawn(|| logging.publish(self.worker, job, &run_id, next_log, logs_closed));
            let delivered = self.execute_run(job, original, release, progress, source, &logging);
            if !matches!(delivered, Ok(true)) {
                logging.stop();
            }
            let published = logs
                .join()
                .map_err(|_| Error::local("A log delivery task stopped unexpectedly"))?;
            if delivered? {
                match published {
                    Ok(true) => {
                        write_delivery_receipt(job, &run_id, &assignment_id)?;
                        return Ok(true);
                    }
                    Ok(false) => {}
                    Err(error) if !self.interrupted.load(Ordering::Acquire) => {
                        eprintln!("Run {run_id} log delivery is pending. {error}");
                    }
                    Err(_) => {}
                }
            }
            Ok(false)
        })
    }

    fn execute_run(
        &self,
        job: &Dir,
        original: Value,
        release: Arc<Release>,
        progress: &RunProgress,
        source: ExecutionSource,
        logging: &log_spool::Delivery,
    ) -> Result<bool> {
        let run_id = required_id(&original["run"], "run_id")?.to_owned();
        let assignment_id = required_id(&original, "assignment_id")?.to_owned();
        let endpoint = format!("/worker/assignments/{run_id}");
        let mut current = original;
        let mut closed = recovery_closed(&current);
        let mut supervisor = None;
        let mut cancellation_control = None;
        let mut recovered_control = cancellation_control::RecoveredControl::default();
        if job.stat("launch.json")?.is_none() {
            if source == ExecutionSource::BoundJournal {
                UnprovenExecution::save(job, &current)?;
                report_unproven(self.worker, &current)?;
                eprintln!("Run {run_id} lost its bound launch journal before recovery.");
                return Ok(false);
            }
            if self.interrupted.load(Ordering::Acquire) {
                return Ok(false);
            }
            if closed {
                check_retained_local_execution(job, &current, &self.worker.lease)?;
                return Ok(false);
            }
            let mut refusal = if source == ExecutionSource::FreshClaim {
                None
            } else {
                let saved = saved_prelaunch_refusal(job, &current, &self.worker.lease)?;
                check_prelaunch_revision(&saved, &current)?;
                Some(saved)
            };
            if source == ExecutionSource::FreshClaim && current["run"]["state"] != "queued" {
                return Err(Error::local(
                    "A new claim is not queued for its first launch",
                ));
            }
            if let Err(error) = release.revalidate() {
                if current["run"]["state"] == "queued"
                    && current["revision"] == 0
                    && current["run"]["started_at"].is_null()
                    && job.stat("execution")?.is_none()
                {
                    let evidence = prelaunch_refusal(job, &current, &self.worker.lease)?;
                    job.write_json("prelaunch-refusal.json", &evidence)?;
                }
                return Err(error);
            }
            let submitted = &current["submission"];
            let declaration = &release.manifest["inputs"];
            let parameters =
                crate::parameters::effective(&declaration["parameters"], &submitted["parameters"])
                    .map_err(|_| {
                        Error::local("Assignment parameters do not match the pinned declaration")
                    })?;
            if parameters != submitted["parameters"] {
                return Err(Error::local("Assignment omitted effective parameters"));
            }
            let input = assigned_inputs(&declaration["files"], &submitted["entries"])?;
            let scratch = job.ensure("downloads")?;
            let mut reconciled = None;
            let prepared = prepare_execution(job, &parameters, |inputs| {
                for entry in &input {
                    let (parent, name) = split(entry.path);
                    let folder = directory_at(inputs, parent)?;
                    if let Some(file) = &entry.file {
                        transfer::download(
                            |method, path| self.worker.transfer_request(method, path),
                            &scratch,
                            Blob {
                                id: file.blob.expect("validated blob ID"),
                                size: file.size,
                                digest: file.digest,
                            },
                            &folder,
                            name,
                            transfer::Retry::worker(self.worker.transfer_authority()),
                            || {
                                if !same_directory(&folder, &directory_at(inputs, parent)?)? {
                                    return Err(Error::local("Worker input destination changed"));
                                }
                                Ok(())
                            },
                        )?;
                    } else {
                        folder.ensure(name)?;
                    }
                }
                let identity = verify_staged_inputs(inputs, &input, &parameters)?;
                if let Some(refusal) = refusal.as_mut() {
                    // A lost acknowledgement leaves staging reusable on the
                    // next lease, without an unexplained execution directory.
                    reconciled =
                        Some(self.recheck_prelaunch(job, &endpoint, &current, Some(refusal))?);
                }
                Ok(identity)
            });
            let input_identity = match prepared {
                Err(error) if run_write_fenced(&error) => return Ok(false),
                result => result?,
            };
            let mut intent = json!({"schema_version": 1, "run_id": run_id, "assignment_id": assignment_id,
                "digest": release.digest, "entrypoint": release.entrypoint, "state": "intent",
                "input_identity_sha256": input_identity});
            let (fresh, checked) = if let Some(reconciled) = reconciled {
                reconciled
            } else {
                job.write_json("launch.json", &intent)?;
                match self.recheck_prelaunch(job, &endpoint, &current, None) {
                    Err(error) if run_write_fenced(&error) => return Ok(false),
                    result => result?,
                }
            };
            current = fresh;
            if !self.authority.load(Ordering::Acquire) || self.interrupted.load(Ordering::Acquire) {
                return Ok(false);
            }
            let validity = checked.earliest(self.worker.validity()?);
            validity.check()?;
            if refusal.is_some() {
                job.write_json("launch.json", &intent)?;
                job.remove_file("prelaunch-refusal.json")?;
                job.sync()?;
            }
            if current["run"]["cancellation"] == "requested" {
                intent["state"] = json!("cancelled");
                intent["started_at"] = Value::Null;
                intent["finished_at"] = json!(local::now()?);
                job.write_json("launch.json", &intent)?;
            } else {
                let executable = std::env::current_exe()?;
                let mut launch = Command::new(executable);
                let (control, writer) = io::pipe()?;
                let flags = fcntl_getfl(&writer).map_err(io::Error::from)?;
                fcntl_setfl(&writer, flags | OFlags::NONBLOCK).map_err(io::Error::from)?;
                launch
                    .arg0(SUPERVISOR)
                    .args([job.path.as_os_str(), release.dir.path.as_os_str()])
                    .args(validity.local_arguments())
                    .process_group(0)
                    .env_clear()
                    .stdin(control)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                validity.check()?;
                match launch.spawn() {
                    Ok(process) => {
                        supervisor = Some(process);
                        cancellation_control = Some(writer);
                    }
                    Err(_) => {
                        intent["state"] = json!("failed");
                        intent["started_at"] = Value::Null;
                        intent["finished_at"] = json!(local::now()?);
                        job.write_json("launch.json", &intent)?;
                    }
                }
            }
        }
        let mut next_inspection = Instant::now();
        let mut awaiting_evidence = false;
        let evidence = loop {
            if !self.authority.load(Ordering::Acquire) || self.interrupted.load(Ordering::Acquire) {
                return Ok(false);
            }
            self.worker.validity()?;
            let snapshot = job.live_json("launch.json")?;
            let verified = bound_launch_ready(job, &snapshot, &current)?;
            let state = required_string(&snapshot, "state")?;
            let terminal = execution_terminal(&snapshot["state"]);
            check_terminal_outcome(&snapshot, &current)?;
            let attached = supervisor.is_none() && !terminal && verified;
            if supervisor.is_none() && !verified {
                if !awaiting_evidence {
                    eprintln!(
                        "Run {run_id} is waiting for verified evidence from its original supervisor."
                    );
                    awaiting_evidence = true;
                    if let Some(updated) = report_unproven(self.worker, &current)? {
                        current = updated;
                        closed = recovery_closed(&current);
                    }
                }
            } else {
                awaiting_evidence = false;
                logging.confirm_source();
            }
            if !closed
                && state == "running"
                && snapshot["started_at"].is_string()
                && (current["run"]["state"] == "queued"
                    || ((supervisor.is_some() || attached) && current["run"]["state"] == "unknown"))
            {
                match report(
                    self.worker,
                    &endpoint,
                    &current,
                    "running",
                    &snapshot["started_at"],
                    &Value::Null,
                    false,
                ) {
                    Ok(fresh) => {
                        current = fresh;
                        closed = recovery_closed(&current);
                    }
                    Err(error) if run_write_fenced(&error) => closed = true,
                    Err(error) => return Err(error),
                }
            }
            if closed {
                logging.stop();
                // Closing service recovery does not destroy or cancel the live local execution.
                cancellation_control = None;
                recovered_control = cancellation_control::RecoveredControl::default();
            }
            if terminal {
                break snapshot;
            }
            if let Some(child) = supervisor.as_mut()
                && child.try_wait()?.is_some()
            {
                let final_snapshot = job.live_json("launch.json")?;
                if execution_terminal(&final_snapshot["state"]) {
                    continue;
                }
                return Err(Error::local(
                    "The local supervisor stopped without a durable outcome",
                ));
            }
            if !closed && Instant::now() >= next_inspection {
                next_inspection = Instant::now() + Duration::from_secs(1);
                match self.worker.inspect_transfer(&endpoint) {
                    Ok(fresh) => {
                        check_same_assignment(&current, &fresh)?;
                        current = fresh;
                        if recovery_closed(&current) {
                            closed = true;
                            continue;
                        }
                    }
                    Err(error) if error.retryable() => continue,
                    Err(error) if run_write_fenced(&error) => {
                        closed = true;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                if state == "running"
                    && (supervisor.is_some() || attached)
                    && execution_budget_due(&current["run"], OffsetDateTime::now_utc())
                {
                    match report(
                        self.worker,
                        &endpoint,
                        &current,
                        state,
                        &snapshot["started_at"],
                        &Value::Null,
                        true,
                    ) {
                        Ok(updated) => {
                            current = updated;
                            if recovery_closed(&current) {
                                closed = true;
                                continue;
                            }
                        }
                        Err(error) if run_write_fenced(&error) => {
                            closed = true;
                            continue;
                        }
                        Err(error) if error.code == "invalid_transition" => continue,
                        Err(error) => return Err(error),
                    }
                }
                if current["run"]["cancellation"] == "requested"
                    && self.authority.load(Ordering::Acquire)
                    && !self.interrupted.load(Ordering::Acquire)
                {
                    if let Some(control) = cancellation_control.as_mut() {
                        let validity = cancellation_control::validity(self.worker.validity()?);
                        validity.check()?;
                        let [monotonic, wall] = validity.local_arguments();
                        let frame = format!("{monotonic} {wall}\n");
                        // This single small pipe write is atomic. The next live poll can retry it.
                        match control.write(frame.as_bytes()) {
                            Ok(size) if size == frame.len() => {}
                            Ok(_) => {
                                return Err(Error::local(
                                    "The supervisor control frame was truncated",
                                ));
                            }
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::BrokenPipe | io::ErrorKind::WouldBlock
                                ) => {}
                            Err(error) => return Err(error.into()),
                        }
                    } else if attached {
                        recovered_control.deliver(
                            job,
                            &current,
                            &self.worker.lease,
                            self.worker.validity()?,
                            self.worker.transfer_authority(),
                        )?;
                    }
                }
            }
            thread::sleep(Duration::from_millis(30));
        };
        if let Some(mut supervisor) = supervisor {
            let _ = supervisor.wait();
        }
        if !closed && !execution_terminal(&current["run"]["state"]) {
            match report(
                self.worker,
                &endpoint,
                &current,
                required_string(&evidence, "state")?,
                &evidence["started_at"],
                &evidence["finished_at"],
                false,
            ) {
                Ok(fresh) => {
                    current = fresh;
                    closed = recovery_closed(&current);
                }
                Err(error) if run_write_fenced(&error) => closed = true,
                Err(error) => return Err(error),
            }
        }
        progress.occupied.store(false, Ordering::Release);
        if closed {
            return Ok(false);
        }
        // A drain that observes expiry from here waits for the task's result.
        // Confirmations can already be in flight while the receipt is still absent.
        progress.settling.store(true, Ordering::Release);
        logging.terminal(evidence["started_at"].is_string());
        self.deliver(job, &endpoint, current, &release)
    }

    fn deliver(
        &self,
        job: &Dir,
        endpoint: &str,
        mut current: Value,
        release: &Release,
    ) -> Result<bool> {
        let mut retry = false;
        let mut delay = Duration::from_millis(250);
        while self.authority.load(Ordering::Acquire) && !self.interrupted.load(Ordering::Acquire) {
            self.worker.validity()?;
            let outcome = (|| {
                if retry {
                    let fresh = self.worker.inspect_transfer(endpoint)?;
                    check_same_assignment(&current, &fresh)?;
                    current = fresh;
                }
                if recovery_closed(&current) {
                    return Err(Error::new(1, "recovery_closed", "Run recovery is closed"));
                }
                settle_result(self.worker, release, job, endpoint, &current)
                    .map_err(result_delivery_error)
            })();
            match outcome {
                Ok(()) => return Ok(true),
                Err(error) if run_write_fenced(&error) => return Ok(false),
                Err(error) if error.retryable() => {
                    eprintln!(
                        "Run {} delivery is pending. {error}",
                        current["run"]["run_id"]
                    );
                    wait_to_retry(self.worker, &mut delay, &error, || false)?;
                    retry = true;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
}

fn assigned_inputs<'a>(slots: &Value, entries: &'a Value) -> Result<Vec<data_tree::Entry<'a>>> {
    let inventory = data_tree::inventory(entries, true)?;
    let roots = inventory.iter().filter(|entry| !entry.path.contains('/'));
    let declared = slots
        .as_object()
        .ok_or_else(|| Error::local("Invalid input declaration"))?;
    for entry in roots.clone() {
        let slot = declared
            .get(entry.path)
            .ok_or_else(|| Error::local("Assignment contains an undeclared input"))?;
        let kind = if entry.file.is_some() {
            Kind::File
        } else {
            Kind::Directory
        };
        if data_tree::declared_kind(slot) != kind || local::folded(entry.path) == "parameters.json"
        {
            return Err(Error::local(
                "Assignment input does not match the pinned declaration",
            ));
        }
    }
    if declared.iter().any(|(path, slot)| {
        slot["required"] != false && !roots.clone().any(|entry| entry.path == path)
    }) {
        return Err(Error::local("Assignment omitted a required input"));
    }
    Ok(inventory)
}

fn staged_input_identity(inputs: &Dir, expected: &[data_tree::Entry<'_>]) -> Result<String> {
    let roots = inputs
        .names()?
        .into_iter()
        .filter(|name| name != "parameters.json")
        .collect::<Vec<_>>();
    let actual = SnapshotPlan::inspect(inputs, &roots)?;
    if !actual.matches_inventory(expected) {
        return Err(Error::corruption());
    }
    let parameters = inputs
        .stat("parameters.json")?
        .ok_or_else(Error::corruption)?;
    if !local::regular(&parameters) || !inputs.same_mount_at("parameters.json", &parameters)? {
        return Err(Error::corruption());
    }
    Ok(actual.staged_identity(&parameters))
}

fn verify_staged_inputs(
    inputs: &Dir,
    expected: &[data_tree::Entry<'_>],
    parameters: &Value,
) -> Result<String> {
    let verified = staged_input_identity(inputs, expected)?;
    if inputs.read_data("parameters.json", crate::parameters::MAX_BYTES)? != canonical(parameters)?
    {
        return Err(Error::corruption());
    }
    for entry in expected {
        let Some(file) = &entry.file else { continue };
        let (parent, name) = split(entry.path);
        let folder = directory_at(inputs, parent)?;
        if !transfer::check_local(
            &folder,
            name,
            &Blob {
                id: file.blob.expect("validated blob ID"),
                size: file.size,
                digest: file.digest,
            },
        )? {
            return Err(Error::corruption());
        }
    }
    if staged_input_identity(inputs, expected)? != verified {
        return Err(Error::corruption());
    }
    Ok(verified)
}

fn prepare_execution<T>(
    job: &Dir,
    parameters: &Value,
    fill: impl FnOnce(&Dir) -> Result<T>,
) -> Result<T> {
    if job.stat("execution")?.is_some() {
        return Err(Error::local(
            "Execution directory already exists without a launch record",
        ));
    }
    let staging = job.ensure_data_directory(".prepare")?;
    let mut opened_inputs = None;
    let result = (|| {
        let inputs = opened_inputs.insert(staging.ensure_data_directory("inputs")?);
        let effective = canonical(parameters)?;
        if inputs.stat("parameters.json")?.is_some() {
            if inputs.read_data("parameters.json", crate::parameters::MAX_BYTES)? != effective {
                return Err(Error::corruption());
            }
        } else {
            inputs.write_new("parameters.json", &effective, Mode::RUSR)?;
        }
        let captured = fill(inputs)?;
        staging.mkdir("outputs")?;
        staging.mkdir("work")?;
        staging.mkdir_data_directory("logs")?;
        staging.mkdir("state")?;
        if !execution_bound(job, ".prepare", &staging, Some(inputs))? {
            return Err(Error::local(
                "The staging directory or its inputs changed before publication",
            ));
        }
        if !job.install_exclusive(".prepare", job, "execution")? {
            return Err(Error::local(
                "Execution directory appeared during preparation",
            ));
        }
        if !execution_bound(job, "execution", &staging, Some(inputs))? {
            return Err(Error::local(
                "The execution directory or its inputs changed during publication",
            ));
        }
        Ok(captured)
    })();
    if result.as_ref().is_err_and(|error| !error.retryable())
        && execution_bound(job, ".prepare", &staging, opened_inputs.as_ref())?
    {
        job.discard_tree(".prepare", &staging)?;
    }
    result
}

fn execution_bound(job: &Dir, name: &str, staging: &Dir, inputs: Option<&Dir>) -> Result<bool> {
    let Ok(current) = directory_at(job, name) else {
        return Ok(false);
    };
    if !staging.same_directory(&current)? {
        return Ok(false);
    }
    if let Some(inputs) = inputs {
        let Ok(current_inputs) = directory_at(&current, "inputs") else {
            return Ok(false);
        };
        return inputs.same_directory(&current_inputs);
    }
    Ok(true)
}

struct LocalProgram<'a> {
    program: Program,
    job: &'a Dir,
    tree: &'a Dir,
    release: &'a Release,
    entry_identity: Stat,
    inputs: Dir,
    outputs: Dir,
    work: Dir,
}

impl LocalProgram<'_> {
    fn spawn(&mut self) -> Result<Child> {
        let job = Dir::open(&self.job.path, false)?;
        let release = Dir::open(&self.release.dir.path, false)?;
        let tree = directory_at(&job, "execution")?;
        if !same_directory(&job, self.job)?
            || !self.job.same_mount_as(&job)?
            || !same_directory(&release, &self.release.dir)?
            || !self.release.dir.same_mount_as(&release)?
            || !local::same_file(
                &self.entry_identity,
                &entrypoint_identity(&open_entrypoint(&release, &self.release.entrypoint)?)?,
            )
            || !same_directory(self.tree, &tree)?
            || !same_directory(&self.inputs, &directory_at(&tree, "inputs")?)?
            || !same_directory(&self.outputs, &directory_at(&tree, "outputs")?)?
            || !same_directory(&self.work, &directory_at(&tree, "work")?)?
        {
            return Err(Error::local(
                "The verified execution or staged release paths changed before launch",
            ));
        }
        self.program
            .command
            .spawn()
            .map_err(|_| Error::local("Could not launch the staged program"))
    }
}

fn same_directory(left: &Dir, right: &Dir) -> Result<bool> {
    let left = left.identity()?;
    let right = right.identity()?;
    Ok((left.st_dev, left.st_ino) == (right.st_dev, right.st_ino))
}

fn open_entrypoint(root: &Dir, entrypoint: &str) -> Result<File> {
    let (parent, name) = split(entrypoint);
    directory_at(root, parent)?.data_file(name)
}

fn entrypoint_identity(file: &File) -> Result<Stat> {
    fstat(file).map_err(|_| Error::local("Could not check the staged entrypoint"))
}

fn verified_entrypoint(release: &Release) -> Result<Stat> {
    let entrypoint = open_entrypoint(&release.dir, &release.entrypoint)?;
    let before = entrypoint_identity(&entrypoint)?;
    let limit = release.entrypoint_fingerprint.0.saturating_add(1);
    let observed = copy_hashed((&entrypoint).take(limit), std::io::sink())?;
    let after = entrypoint_identity(&entrypoint)?;
    let current = entrypoint_identity(&open_entrypoint(&release.dir, &release.entrypoint)?)?;
    if observed != release.entrypoint_fingerprint
        || !local::same_file(&before, &after)
        || !local::same_file(&before, &current)
    {
        return Err(Error::local(
            "The staged entrypoint no longer matches the pinned release",
        ));
    }
    Ok(before)
}

fn local_program<'a>(
    release: &'a Release,
    job: &'a Dir,
    tree: &'a Dir,
    id: &str,
) -> Result<LocalProgram<'a>> {
    let entry_identity = verified_entrypoint(release)?;
    let inputs = directory_at(tree, "inputs")?;
    let outputs = directory_at(tree, "outputs")?;
    let work = directory_at(tree, "work")?;
    let mut program = release
        .runtime
        .command(&release.dir.path.join(&release.entrypoint), job)?;
    program
        .command
        .arg(&inputs.path)
        .arg(&outputs.path)
        .current_dir(&work.path)
        .process_group(0)
        .stdin(Stdio::null())
        .env_clear()
        .env("TOOL_RUN_ID", id)
        .env("TOOL_RUN_DIR", &tree.path)
        .env("TOOL_MODEL_DIR", &release.dir.path)
        .env("HOME", &tree.path)
        .env("PATH", "/usr/bin:/bin");
    Ok(LocalProgram {
        program,
        job,
        tree,
        release,
        entry_identity,
        inputs,
        outputs,
        work,
    })
}

struct TrialClock {
    started: Instant,
    started_at: OffsetDateTime,
    deadline: OffsetDateTime,
    budget: Duration,
}

impl TrialClock {
    fn new(budget: Duration) -> Self {
        let started = Instant::now();
        let started_at = OffsetDateTime::now_utc();
        Self {
            started,
            started_at,
            deadline: started_at + budget,
            budget,
        }
    }

    fn check(&self) -> Result<()> {
        self.check_at(Instant::now(), OffsetDateTime::now_utc())
    }

    fn check_at(&self, monotonic: Instant, utc: OffsetDateTime) -> Result<()> {
        if monotonic.duration_since(self.started) >= self.budget || utc >= self.deadline {
            return Err(Error::new(
                1,
                "smoke_test_timeout",
                "The staged smoke trial exceeded its deadline",
            ));
        }
        Ok(())
    }
}

fn saved_trial_pass(job: &Dir, id: &str, digest: &str) -> Result<bool> {
    if job.stat("trial.json")?.is_none() {
        return Ok(false);
    }
    let record = job.json("trial.json")?;
    if record["schema_version"] == 1
        && record["trial_id"] == id
        && record["digest"] == digest
        && record["state"] == "passed"
        && record["workspace"] == json!(job.path.join("execution"))
        && record["durably_confirmed_at"].is_string()
        && timely_trial_pass(&record, trial_timestamp(&record, "durably_confirmed_at")?)?
    {
        return Ok(true);
    }
    Err(Error::new(
        1,
        "trial_unknown",
        "The previous smoke trial has no confirmed passing result. Its original evidence was retained.",
    ))
}

fn trial_timestamp(record: &Value, key: &str) -> Result<OffsetDateTime> {
    OffsetDateTime::parse(required_string(record, key)?, &Rfc3339)
        .map_err(|_| Error::local("The saved smoke trial timeline is invalid"))
}

fn timely_trial_pass(record: &Value, confirmed_at: OffsetDateTime) -> Result<bool> {
    let finished_at = trial_timestamp(record, "finished_at")?;
    Ok(trial_timestamp(record, "started_at")? <= finished_at
        && finished_at <= confirmed_at
        && confirmed_at < trial_timestamp(record, "deadline")?)
}

fn persist_trial_pass(
    job: &Dir,
    record: &mut Value,
    finished_at: OffsetDateTime,
    confirm: impl FnOnce() -> Result<OffsetDateTime>,
) -> Result<()> {
    let sync = |record: &Value| {
        job.write_json("trial.json", record).map_err(|_| {
            Error::new(
                1,
                "trial_unknown",
                "Could not durably save the staged smoke trial proof",
            )
        })
    };
    let encoded = finished_at
        .format(&Rfc3339)
        .map_err(|_| Error::local("Invalid smoke completion time"))?;
    record["finished_at"] = json!(encoded);
    record["state"] = json!("passed");
    sync(record)?;
    let confirmed_at = confirm()?;
    if !timely_trial_pass(record, confirmed_at)? {
        return Err(Error::new(
            1,
            "trial_unknown",
            "The smoke trial timeline could not confirm a timely pass",
        ));
    }
    let encoded = confirmed_at
        .format(&Rfc3339)
        .map_err(|_| Error::local("Invalid smoke proof confirmation time"))?;
    record["durably_confirmed_at"] = json!(encoded);
    sync(record)
}

#[cfg(test)]
fn wait_for_trial(child: &mut Child, check: &impl Fn() -> Result<()>) -> Result<()> {
    let group = Pid::from_raw(i32::try_from(child.id()).map_err(|_| unknown_trial())?)
        .ok_or_else(unknown_trial)?;
    loop {
        let leader = trial_leader(child)?;
        if let Some(status) = leader
            && trial_group_settled(group)?
        {
            check()?;
            return if status.success() {
                Ok(())
            } else {
                Err(Error::new(
                    1,
                    "smoke_test_failed",
                    "The staged smoke program did not exit successfully",
                ))
            };
        }
        if let Err(error) = check() {
            if leader.is_some() {
                // A reaped leader no longer pins the numeric PGID. A
                // positive signal-zero probe is not permission to signal.
                return Err(unknown_trial());
            }
            terminate_trial(child, group)?;
            return Err(error);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn unknown_trial() -> Error {
    Error::new(
        1,
        "trial_unknown",
        "Could not establish that the staged smoke process group settled",
    )
}

fn trial_leader(child: &mut Child) -> Result<Option<ExitStatus>> {
    child.try_wait().map_err(|_| unknown_trial())
}

fn trial_group_settled(group: Pid) -> Result<bool> {
    process_group_settled(group).map_err(|_| unknown_trial())
}

fn process_group_settled(group: Pid) -> rustix::io::Result<bool> {
    match test_kill_process_group(group) {
        Ok(()) | Err(rustix::io::Errno::PERM) => Ok(false),
        Err(rustix::io::Errno::SRCH) => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
fn terminate_trial(child: &mut Child, group: Pid) -> Result<()> {
    let signal = |kind| match kill_process_group(group, kind) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(_) => Err(unknown_trial()),
    };
    signal(Signal::TERM)?;
    let grace = Instant::now() + Duration::from_secs(10);
    loop {
        let leader = trial_leader(child)?;
        if leader.is_some() && trial_group_settled(group)? {
            return Ok(());
        }
        if Instant::now() >= grace {
            if leader.is_some() {
                return Err(unknown_trial());
            }
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    signal(Signal::KILL)?;
    let confirmation = Instant::now() + Duration::from_secs(2);
    while Instant::now() < confirmation {
        if trial_leader(child)?.is_some() && trial_group_settled(group)? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(unknown_trial())
}

fn compare_smoke_outputs(
    expected: &Dir,
    actual: &Dir,
    slots: &Value,
    check: &impl Fn() -> Result<()>,
) -> Result<()> {
    check()?;
    let reference_tree = publication::file_tree(expected, slots, false)?;
    let actual_tree = SnapshotPlan::inspect(actual, &actual.names()?)?;
    if let Some(path) = reference_tree
        .paths()
        .find(|path| actual_tree.kind(path) != reference_tree.kind(path))
        .or_else(|| {
            actual_tree
                .paths()
                .find(|path| reference_tree.kind(path).is_none())
        })
    {
        return Err(smoke_mismatch(path));
    }
    let mut reference = [0; 65536];
    let mut computed = [0; 65536];
    for name in reference_tree
        .paths()
        .filter(|path| reference_tree.kind(path) == Some(Kind::File))
    {
        let (parent, leaf) = split(name);
        let mut wanted = directory_at(expected, parent)?.data_file(leaf)?;
        let mut made = directory_at(actual, parent)?.data_file(leaf)?;
        let size = wanted.metadata()?.len();
        if made.metadata()?.len() != size {
            return Err(smoke_mismatch(name));
        }
        let mut remaining = size;
        while remaining != 0 {
            check()?;
            let chunk = remaining.min(reference.len() as u64) as usize;
            wanted.read_exact(&mut reference[..chunk])?;
            made.read_exact(&mut computed[..chunk])?;
            if reference[..chunk] != computed[..chunk] {
                return Err(smoke_mismatch(name));
            }
            remaining -= chunk as u64;
        }
        if wanted.read(&mut reference[..1])? != 0 || made.read(&mut computed[..1])? != 0 {
            return Err(smoke_mismatch(name));
        }
    }
    check()
}

fn leader_start_time(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

fn trial_process_group(record: &Value) -> Result<Option<Pid>> {
    let Some(raw) = record.get("process_group") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    raw.as_u64()
        .and_then(|value| i32::try_from(value).ok())
        .and_then(Pid::from_raw)
        .map(Some)
        .ok_or_else(|| Error::local("The saved trial process group is invalid"))
}

fn terminate_recovered_trial(group: Pid) -> Result<()> {
    let signal = |kind| match kill_process_group(group, kind) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(_) => Err(unknown_trial()),
    };
    signal(Signal::TERM)?;
    let grace = Instant::now() + Duration::from_secs(10);
    while Instant::now() < grace {
        if trial_group_settled(group)? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    signal(Signal::KILL)?;
    let confirmation = Instant::now() + Duration::from_secs(2);
    while Instant::now() < confirmation {
        if trial_group_settled(group)? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(unknown_trial())
}

fn mark_trial_state(job: &Dir, record: &mut Value, state: &str) -> Result<()> {
    record["state"] = json!(state);
    record["finished_at"] = json!(local::now()?);
    job.write_json("trial.json", record)
}

fn recover_smoke_trial(
    job: &Dir,
    record: &mut Value,
    id: &str,
    digest: &str,
    interrupted: &AtomicBool,
) -> Result<Value> {
    if record["trial_id"] != id || record["digest"] != digest {
        return Err(Error::local("The saved smoke trial identity changed"));
    }
    let Some(group) = trial_process_group(record)? else {
        mark_trial_state(job, record, "unknown")?;
        return Err(unknown_trial());
    };
    let deadline = trial_timestamp(record, "deadline")?;
    loop {
        if interrupted.load(Ordering::Acquire) {
            return Err(Error::new(
                130,
                "interrupted",
                "Sharing stopped while a staged smoke trial was running",
            ));
        }
        if OffsetDateTime::now_utc() >= deadline {
            if trial_group_settled(group)? {
                mark_trial_state(job, record, "unknown")?;
                return Err(unknown_trial());
            }
            terminate_recovered_trial(group)?;
            mark_trial_state(job, record, "timed_out")?;
            return Err(Error::new(
                1,
                "smoke_test_timeout",
                "The staged smoke trial exceeded its deadline",
            ));
        }
        if trial_group_settled(group)? {
            mark_trial_state(job, record, "unknown")?;
            return Err(unknown_trial());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn run_smoke_trial_task(
    home_path: PathBuf,
    release: Arc<Release>,
    id: String,
    worker: Option<Worker>,
    authority: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
) -> Result<Value> {
    let home = Dir::open(&home_path, false)?;
    let job = home.ensure("trials")?.ensure(&id)?;
    let _lock = job.lock("trial.lock")?;
    let attestation = json!({
        "trial_id": id,
        "digest": release.digest,
        "outcome": "passed",
    });
    if job.stat("trial.json")?.is_some() {
        let mut record = job.json("trial.json")?;
        if record["schema_version"] != 1
            || record["trial_id"] != id
            || record["digest"] != release.digest
        {
            return Err(Error::local("The saved smoke trial identity changed"));
        }
        match record["state"].as_str() {
            Some("passed") => {
                if saved_trial_pass(&job, &id, &release.digest)? {
                    return Ok(attestation);
                }
            }
            Some("intent" | "running") => {
                return recover_smoke_trial(&job, &mut record, &id, &release.digest, &interrupted);
            }
            Some("unknown") => return Err(unknown_trial()),
            Some("failed" | "timed_out" | "interrupted") => {
                return Err(Error::new(
                    1,
                    "trial_failed",
                    "The previous smoke trial did not pass; repair the candidate before a fresh attempt",
                ));
            }
            _ => return Err(Error::local("The saved smoke trial state is invalid")),
        }
    }
    let worker = worker.ok_or_else(|| Error::local("A fresh smoke trial requires a live lease"))?;
    worker.validity()?.check()?;
    if !authority.load(Ordering::Acquire) {
        return Err(Error::local(
            "The worker lost authority before the staged smoke trial",
        ));
    }
    release.revalidate()?;
    let fixture = publication::smoke_fixture(&release.dir, &release.manifest)?
        .ok_or_else(|| Error::local("A trial registration omitted its staged fixture"))?;
    let fixture_inputs =
        publication::file_tree(&fixture.inputs, &release.manifest["inputs"]["files"], true)?;
    let names = fixture
        .inputs
        .names()?
        .into_iter()
        .filter(|name| name != "parameters.json")
        .collect::<Vec<_>>();
    prepare_execution(&job, &fixture.parameters, |inputs| {
        fixture_inputs.freeze(&fixture.inputs, inputs, &names)?;
        Ok(())
    })?;
    let tree = directory_at(&job, "execution")?;
    let logs = directory_at(&tree, "logs")?;
    logs.write_new("stdout", b"", PRIVATE)?;
    logs.write_new("stderr", b"", PRIVATE)?;
    let mut launch = local_program(&release, &job, &tree, &id)?;
    launch
        .program
        .command
        .stdout(logs.append_file("stdout")?)
        .stderr(logs.append_file("stderr")?);
    let clock = TrialClock::new(fixture.budget);
    let started_at = clock
        .started_at
        .format(&Rfc3339)
        .map_err(|_| Error::local("Invalid smoke start time"))?;
    let deadline = clock
        .deadline
        .format(&Rfc3339)
        .map_err(|_| Error::local("Invalid smoke deadline"))?;
    let mut record = json!({
        "schema_version": 1,
        "trial_id": id,
        "digest": release.digest,
        "workspace": tree.path,
        "started_at": started_at,
        "deadline": deadline,
        "state": "intent",
    });
    job.write_json("trial.json", &record)?;
    worker.validity()?.check()?;
    if interrupted.load(Ordering::Acquire) {
        mark_trial_state(&job, &mut record, "interrupted")?;
        return Err(Error::new(
            130,
            "interrupted",
            "Sharing was interrupted before the staged smoke trial",
        ));
    }
    if !authority.load(Ordering::Acquire) {
        mark_trial_state(&job, &mut record, "interrupted")?;
        return Err(Error::local(
            "The worker lost authority before the staged smoke trial",
        ));
    }
    let mut child = match launch.spawn() {
        Ok(child) => child,
        Err(_) => {
            mark_trial_state(&job, &mut record, "failed")?;
            return Err(Error::local("Could not launch the staged smoke program"));
        }
    };
    let pid = child.id();
    let group = Pid::from_raw(i32::try_from(pid).map_err(|_| unknown_trial())?)
        .ok_or_else(unknown_trial)?;
    record["state"] = json!("running");
    record["process_id"] = json!(pid);
    record["process_group"] = json!(pid);
    if let Some(start) = leader_start_time(pid) {
        record["leader_start_time"] = json!(start);
    }
    job.write_json("trial.json", &record)?;
    let deadline_due = |now: OffsetDateTime| now >= clock.deadline;
    let result = loop {
        if interrupted.load(Ordering::Acquire) {
            break Err(Error::new(
                130,
                "interrupted",
                "Sharing stopped while a staged smoke trial was running",
            ));
        }
        let leader = trial_leader(&mut child)?;
        let settled = trial_group_settled(group)?;
        if leader.is_some() && settled {
            break if clock.check().is_err() || deadline_due(OffsetDateTime::now_utc()) {
                Err(Error::new(
                    1,
                    "smoke_test_timeout",
                    "The staged smoke trial exceeded its deadline",
                ))
            } else {
                leader.map_or_else(
                    || Err(unknown_trial()),
                    |status| {
                        if status.success() {
                            Ok(())
                        } else {
                            Err(Error::new(
                                1,
                                "smoke_test_failed",
                                "The staged smoke program did not exit successfully",
                            ))
                        }
                    },
                )
            };
        }
        if clock.check().is_err() || deadline_due(OffsetDateTime::now_utc()) {
            match terminate_recovered_trial(group) {
                Ok(()) => {
                    let _ = child.wait();
                    break Err(Error::new(
                        1,
                        "smoke_test_timeout",
                        "The staged smoke trial exceeded its deadline",
                    ));
                }
                Err(error) => break Err(error),
            }
        }
        thread::sleep(Duration::from_millis(20));
    };
    let result = result.and_then(|()| {
        logs.data_file("stdout")?.sync_all()?;
        logs.data_file("stderr")?.sync_all()?;
        let outputs = directory_at(&tree, "outputs")?;
        compare_smoke_outputs(
            &fixture.expected,
            &outputs,
            &release.manifest["outputs"],
            &|| {
                clock.check()?;
                Ok(())
            },
        )?;
        release.revalidate()?;
        let finished_at = OffsetDateTime::now_utc();
        clock.check_at(Instant::now(), finished_at)?;
        persist_trial_pass(&job, &mut record, finished_at, || {
            let confirmed_at = OffsetDateTime::now_utc();
            clock.check_at(Instant::now(), confirmed_at)?;
            Ok(confirmed_at)
        })?;
        Ok(())
    });
    if let Err(error) = &result
        && error.code != "interrupted"
    {
        let state = match error.code.as_str() {
            "smoke_test_timeout" => "timed_out",
            "trial_unknown" => "unknown",
            _ => "failed",
        };
        mark_trial_state(&job, &mut record, state)?;
    }
    result?;
    if !saved_trial_pass(&job, &id, &release.digest)? {
        return Err(Error::new(
            1,
            "trial_unknown",
            "The finished smoke trial proof is missing",
        ));
    }
    Ok(attestation)
}

fn smoke_mismatch(path: &str) -> Error {
    Error::new(
        1,
        "smoke_test_mismatch",
        "The staged smoke trial's output differs from its expected fixture",
    )
    .with_details(json!({"path": path}))
}

pub fn supervise(job: &Path, release: &Path, validity: Validity) -> Result<()> {
    validity.check()?;
    let job = Dir::open(job, false)?;
    let singleton = job.lock(SUPERVISOR_LOCK)?;
    let mut journal = job.json("launch.json")?;
    let id = required_id(&journal, "run_id")?.to_owned();
    let digest = required_string(&journal, "digest")?.to_owned();
    let entry = required_string(&journal, "entrypoint")?.to_owned();
    local::portable(&entry)?;
    if journal["schema_version"] != 1
        || journal["state"] != "intent"
        || job.path.file_name().and_then(|name| name.to_str()) != Some(&id)
        || release.file_name().and_then(|name| name.to_str()) != Some(&digest)
    {
        return Err(Error::local("No matching durable local launch intent"));
    }
    let releases = Dir::open(
        release
            .parent()
            .ok_or_else(|| Error::local("Missing release state"))?,
        false,
    )?;
    let release = Release::open(&releases, &digest)?;
    if release.entrypoint != entry {
        return Err(Error::local(
            "The launch intent identifies a different staged entrypoint",
        ));
    }
    let tree = directory_at(&job, "execution")?;
    let logs = log_spool::Capture::open(directory_at(&tree, "logs")?)?;
    let mut launch = local_program(&release, &job, &tree, &id)?;
    launch
        .program
        .command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let assignment = job.json_bounded("assignment.json", data_tree::MAX_ASSIGNMENT_JSON_BYTES)?;
    if assignment["assignment_id"] != journal["assignment_id"]
        || assignment["digest"] != digest
        || assignment["run"]["run_id"] != id
    {
        return Err(Error::corruption());
    }
    let input = assigned_inputs(
        &release.manifest["inputs"]["files"],
        &assignment["submission"]["entries"],
    )?;
    let verified = if let Some(expected) = journal.get("input_identity_sha256") {
        staged_input_identity(&launch.inputs, &input).and_then(|current| {
            if expected != &current {
                return Err(Error::corruption());
            }
            Ok(current)
        })
    } else {
        verify_staged_inputs(
            &launch.inputs,
            &input,
            &assignment["submission"]["parameters"],
        )
    };
    if let Err(error) = verified {
        journal["state"] = json!("failed");
        journal["started_at"] = Value::Null;
        journal["finished_at"] = json!(local::now()?);
        job.write_json("launch.json", &journal)?;
        return Err(error);
    }
    journal["state"] = json!("spawning");
    journal["supervisor_pid"] = json!(process::id());
    journal["supervisor_lock"] = local_lock_identity(&fstat(&singleton).map_err(io::Error::from)?);
    journal["cancellation_control"] = json!(local::unique());
    let control_binding =
        cancellation_control::binding(&journal, &assignment)?.ok_or_else(Error::corruption)?;
    job.write_json("launch.json", &journal)?;
    let cancellation = supervisor_cancellation()?;
    let began = local::now()?;
    validity.check()?;
    if cancellation
        .try_recv()
        .is_ok_and(|intent| intent.check().is_ok())
    {
        journal["state"] = json!("cancelled");
        journal["started_at"] = Value::Null;
        journal["finished_at"] = json!(local::now()?);
        return job.write_json("launch.json", &journal);
    }
    match launch.spawn() {
        Ok(process) => {
            journal["state"] = json!("running");
            journal["started_at"] = json!(began);
            journal["process_id"] = json!(process.id());
            job.write_json("launch.json", &journal)?;
            journal["state"] = json!(settle_local_process(process, logs, || {
                cancellation
                    .try_recv()
                    .ok()
                    .filter(|intent| intent.check().is_ok())
                    .or_else(|| cancellation_control::pending(&job, &control_binding))
            })?);
        }
        Err(_) => {
            journal["state"] = json!("failed");
            journal["started_at"] = Value::Null;
        }
    }
    journal["finished_at"] = json!(local::now()?);
    job.write_json("launch.json", &journal)
}

fn supervisor_cancellation() -> Result<Receiver<Validity>> {
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new().spawn(move || {
        // Stdin is the original sharing process's private control pipe. The job still uses /dev/null.
        let mut input = io::stdin().lock();
        let mut line = String::new();
        while (&mut input)
            .take(128)
            .read_line(&mut line)
            .is_ok_and(|bytes| bytes > 0)
        {
            if let Some((monotonic, wall)) = line
                .strip_suffix('\n')
                .and_then(|frame| frame.split_once(' '))
                && let Some(validity) = Validity::from_local_arguments(monotonic, wall)
                && validity.check().is_ok()
            {
                let _ = send.try_send(validity);
            }
            line.clear();
        }
    })?;
    Ok(receive)
}

fn settle_local_process(
    mut child: Child,
    capture: log_spool::Capture,
    cancellation: impl Fn() -> Option<Validity>,
) -> Result<&'static str> {
    let group = i32::try_from(child.id())
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| Error::local("The started job has no valid process group"))?;
    let output = child
        .stdout
        .take()
        .ok_or_else(|| Error::local("Missing stdout pipe"))?;
    let diagnostics = child
        .stderr
        .take()
        .ok_or_else(|| Error::local("Missing stderr pipe"))?;
    let capture = Mutex::new(capture);
    thread::scope(|scope| {
        let output =
            scope.spawn(|| log_spool::drain(output, crate::logging::Stream::Stdout, &capture));
        let diagnostics =
            scope.spawn(|| log_spool::drain(diagnostics, crate::logging::Stream::Stderr, &capture));
        let mut grace = None;
        let mut escalated = false;
        let mut terminated_live_leader = false;
        let mut signalled_live_leader = false;
        let mut next_membership_check = Instant::now();
        loop {
            // The unreaped direct child pins the process-group identity across both signals.
            let terminal = waitid(
                WaitId::Pid(group),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )
            .map_err(io::Error::from)?
            .is_some();
            let now = Instant::now();
            if terminal
                && output.is_finished()
                && diagnostics.is_finished()
                && now >= next_membership_check
            {
                if !group_has_other_members(group)? {
                    break;
                }
                next_membership_check = now + Duration::from_millis(100);
            }
            if let Some(deadline) = grace {
                if now >= deadline && !escalated {
                    let sent = signal_local_group(group, Signal::KILL)?;
                    signalled_live_leader = sent && !terminal;
                    escalated = true;
                }
            } else if cancellation().is_some_and(|intent| intent.check().is_ok())
                && signal_local_group(group, Signal::TERM)?
            {
                grace = Some(Instant::now() + Duration::from_secs(10));
                terminated_live_leader = !terminal;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let status = child.wait()?;
        // After reaping the leader, a numeric PGID is safe only for an
        // absence check. Never signal that group by this number.
        while !process_group_settled(group)
            .map_err(|_| Error::local("Could not establish that the local job group settled"))?
        {
            thread::sleep(Duration::from_millis(20));
        }
        let streams_closed = [output, diagnostics]
            .into_iter()
            .map(|drain| drain.join().is_ok_and(|result| result.is_ok()))
            .fold(true, |settled, closed| settled & closed);
        // A missing seal keeps log delivery incomplete, without changing the execution outcome.
        if let Ok(mut capture) = capture.lock() {
            let _ = capture.seal(streams_closed);
        }
        Ok(
            if (terminated_live_leader && status.signal() == Some(Signal::TERM.as_raw()))
                || (signalled_live_leader && status.signal() == Some(Signal::KILL.as_raw()))
            {
                "cancelled"
            } else if status.success() {
                "succeeded"
            } else {
                "failed"
            },
        )
    })
}

// Membership only decides when to reap. Both signals still require the unreaped original child.
#[cfg(target_os = "linux")]
fn group_has_other_members(group: Pid) -> io::Result<bool> {
    for entry in std::fs::read_dir("/proc")? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        if pid != group {
            match rustix::process::getpgid(Some(pid)) {
                Ok(member) if member == group => return Ok(true),
                Ok(_) | Err(rustix::io::Errno::SRCH) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn group_has_other_members(group: Pid) -> io::Result<bool> {
    let id = group.as_raw_pid().to_string();
    let result = Command::new("/bin/ps")
        .args(["-x", "-g", &id, "-o", "pid=", "-o", "pgid="])
        .env_clear()
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(
            "Could not inspect the original local process group",
        ));
    }
    let parsed = String::from_utf8(result.stdout).map_err(io::Error::other)?;
    let mut leader_seen = false;
    for line in parsed.lines() {
        let pair: Vec<_> = line.split_whitespace().collect();
        match pair.as_slice() {
            [pid, pgid] if *pgid == id && *pid == id => leader_seen = true,
            [pid, pgid] if *pgid == id && pid.parse::<u32>().is_ok_and(|pid| pid > 0) => {
                return Ok(true);
            }
            _ => return Err(io::Error::other("Invalid local process-group observation")),
        }
    }
    if !leader_seen {
        return Err(io::Error::other(
            "The original process-group leader was not visible",
        ));
    }
    Ok(false)
}

fn signal_local_group(group: Pid, signal: Signal) -> Result<bool> {
    match kill_process_group(group, signal) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

fn wait_to_retry(
    worker: &Worker,
    delay: &mut Duration,
    error: &Error,
    stopped: impl Fn() -> bool,
) -> Result<()> {
    let jitter = Uuid::new_v4().as_u128() % (delay.as_millis() + 1);
    let wait = Duration::from_millis(jitter as u64).max(error.retry_after.unwrap_or_default());
    let retry = transfer::Retry::worker(worker.transfer_authority());
    let start = Instant::now();
    while let Some(left) = wait.checked_sub(start.elapsed()) {
        if left.is_zero() || stopped() {
            break;
        }
        retry.pause(left.min(Duration::from_millis(100)))?;
    }
    *delay = (*delay * 2).min(Duration::from_secs(10));
    Ok(())
}

fn execution_budget_due(run: &Value, now: OffsetDateTime) -> bool {
    let budget = &run["execution_budget"];
    run["state"] == "running"
        && budget["requested_at"].is_null()
        && budget["deadline"].as_str().is_some_and(|deadline| {
            OffsetDateTime::parse(deadline, &Rfc3339).is_ok_and(|deadline| now >= deadline)
        })
}

fn report(
    worker: &Worker,
    endpoint: &str,
    observation: &Value,
    state: &str,
    start: &Value,
    finish: &Value,
    budget_expired: bool,
) -> Result<Value> {
    let revision = next_execution_revision(observation)?;
    let mut body =
        json!({"revision": revision, "state": state, "started_at": start, "finished_at": finish});
    if budget_expired {
        body["budget_expired"] = json!(true);
    }
    let updated = send_execution_report(worker, endpoint, &body)?;
    if updated["assignment_id"] != observation["assignment_id"]
        || updated["revision"] != revision
        || updated["run"]["state"] != state
    {
        return Err(Error::local(
            "The service did not acknowledge the execution observation",
        ));
    }
    Ok(updated)
}

fn next_execution_revision(observation: &Value) -> Result<u64> {
    required_number(observation, "revision")?
        .checked_add(1)
        .ok_or_else(|| Error::local("The execution revision is exhausted"))
}

fn queued_prelaunch_report(revision: u64) -> Value {
    json!({"revision": revision, "state": "queued", "started_at": null, "finished_at": null})
}

fn send_execution_report(worker: &Worker, endpoint: &str, body: &Value) -> Result<Value> {
    let path = format!("{endpoint}/execution");
    let mut delay = Duration::from_millis(250);
    loop {
        let result = worker
            .transfer_request(Method::PUT, &path)?
            .value(body)?
            .json_bounded(&[200], data_tree::MAX_ASSIGNMENT_JSON_BYTES);
        match result {
            Err(error)
                if error.retryable() || error.http_status.is_some_and(|status| status >= 500) =>
            {
                // A failed reply can follow an already committed revision.
                // Preserve both the live lease and the original report.
                wait_to_retry(worker, &mut delay, &error, || false)?;
            }
            response => return response,
        }
    }
}

fn prepared_result(job: &Dir) -> Result<Option<Value>> {
    job.stat(PREPARED_RESULT)?
        .map(|_| job.json_bounded(PREPARED_RESULT, data_tree::MAX_INVENTORY_JSON_BYTES))
        .transpose()
}

fn check_committed_result(result: &Value, prepared: Option<&Value>) -> Result<()> {
    if !result["complete"].is_boolean() || prepared.is_some_and(|expected| expected != result) {
        return Err(Error::corruption());
    }
    data_tree::inventory(&result["entries"], true)?;
    Ok(())
}

fn settle_result(
    worker: &Worker,
    release: &Release,
    job: &Dir,
    endpoint: &str,
    assignment: &Value,
) -> Result<()> {
    let saved = prepared_result(job)?;
    let committed = assignment["run"]
        .get("result")
        .ok_or_else(Error::corruption)?;
    if !committed.is_null() {
        return check_committed_result(committed, saved.as_ref());
    }
    let (result, _) = publish_outputs(worker, release, job, assignment, saved.as_ref())?;
    if let Some(expected) = saved {
        if expected != result {
            return Err(Error::corruption());
        }
    } else {
        job.write_json(PREPARED_RESULT, &result)?;
    }
    let finalized = loop {
        let error = match worker
            .transfer_request(Method::PUT, &format!("{endpoint}/result"))?
            .value(&result)?
            .json_bounded(&[200], data_tree::MAX_INVENTORY_JSON_BYTES)
        {
            Ok(finalized) => break finalized,
            Err(error) if !error.rejects_operation() || error.code == "blob_conflict" => error,
            Err(error) => return Err(error),
        };
        let current = worker.inspect_transfer(endpoint)?;
        check_same_assignment(assignment, &current)?;
        let committed = &current["run"]["result"];
        if !committed.is_null() {
            break committed.clone();
        }
        if error.code != "blob_conflict" {
            return Err(error);
        }
        // A conflict alone does not establish expiry. Only retry if a saved upload
        // required restoration, and keep the exact prepared manifest and blob IDs.
        let (recovered, restored) = publish_outputs(worker, release, job, &current, Some(&result))?;
        if recovered != result {
            return Err(Error::corruption());
        }
        if !restored {
            return Err(error);
        }
    };
    if finalized != result {
        return Err(Error::corruption());
    }
    Ok(())
}

fn check_same_assignment(previous: &Value, current: &Value) -> Result<()> {
    if ["assignment_id", "digest", "submission"]
        .iter()
        .any(|field| previous[*field] != current[*field])
        || previous["run"]["run_id"] != current["run"]["run_id"]
    {
        return Err(Error::corruption());
    }
    Ok(())
}

fn output_upload_name(slots: &serde_json::Map<String, Value>, path: &str) -> Result<String> {
    if path.contains('/') {
        return Ok(format!("path-{}.json", local::hash(path.as_bytes())));
    }
    // The original file-only worker keyed these operations by declaration ordinal.
    let index = slots
        .keys()
        .position(|name| name == path)
        .ok_or_else(Error::corruption)?;
    Ok(format!("{index}.json"))
}

fn freeze_output_snapshot(
    job: &Dir,
    capture: impl FnOnce(&Dir) -> Result<Value>,
) -> Result<(Dir, Value)> {
    let staged = format!(".output-{}", local::unique());
    let snapshot = job
        .mkdir_data_directory(&staged)
        .map_err(snapshot_pending)?;
    let result = (|| {
        let inventory = capture(&snapshot).map_err(snapshot_pending)?;
        if job.stat(OUTPUT_SNAPSHOT)?.is_some() {
            return Err(output_snapshot_integrity());
        }
        job.open_owned_directory(&staged, &snapshot)?;
        record_output_snapshot(job, &staged, &snapshot, &inventory).map_err(snapshot_pending)?;
        let published = install_output_snapshot(job, &staged, &snapshot)?;
        Ok((published, inventory))
    })();
    // Installation may have committed even if it reported a sync error. Once
    // the ownership record exists, reopening can reconcile either name.
    if result.is_err() && matches!(job.stat(OUTPUT_SNAPSHOT_OWNER), Ok(None)) {
        let _ = job.discard_staged_directory(&staged, &snapshot);
    }
    result
}

fn output_snapshot_integrity() -> Error {
    Error::new(
        1,
        "integrity_error",
        "The saved output snapshot does not match the worker's ownership record",
    )
}

fn output_snapshot_owner(staged: &str, snapshot: &Dir, inventory_sha256: &str) -> Result<Value> {
    let identity = snapshot.identity()?;
    Ok(json!({
        "staging": staged,
        "device": identity.st_dev.to_string(),
        "inode": identity.st_ino.to_string(),
        "inventory_sha256": inventory_sha256,
    }))
}

fn record_output_snapshot(
    job: &Dir,
    staged: &str,
    snapshot: &Dir,
    inventory: &Value,
) -> Result<()> {
    let bytes = canonical(inventory)?;
    if bytes.len() > data_tree::MAX_INVENTORY_JSON_BYTES {
        return Err(output_tree_integrity());
    }
    snapshot.write_private_file("inventory.json", &bytes)?;
    snapshot.write_new(OUTPUT_SNAPSHOT_MARKER, staged.as_bytes(), PRIVATE)?;
    job.write_private_file(
        OUTPUT_SNAPSHOT_OWNER,
        &canonical(&output_snapshot_owner(
            staged,
            snapshot,
            &local::hash(&bytes),
        )?)?,
    )
}

fn install_output_snapshot(job: &Dir, staged: &str, snapshot: &Dir) -> Result<Dir> {
    job.install_owned_directory(staged, snapshot, job, OUTPUT_SNAPSHOT)
        .map_err(snapshot_pending)?
        .ok_or_else(output_snapshot_integrity)
}

fn open_output_snapshot(
    job: &Dir,
    prepared: bool,
    capture: impl FnOnce(&Dir) -> Result<Value>,
) -> Result<(Dir, Value)> {
    let access_error = |error| snapshot_read_error(error, output_snapshot_integrity);
    let published = job.stat(OUTPUT_SNAPSHOT).map_err(access_error)?.is_some();
    if job
        .stat(OUTPUT_SNAPSHOT_OWNER)
        .map_err(access_error)?
        .is_none()
    {
        if published || prepared {
            return Err(output_snapshot_integrity());
        }
        return freeze_output_snapshot(job, capture);
    }
    let owner = job
        .read_data(OUTPUT_SNAPSHOT_OWNER, 1024)
        .and_then(|bytes| local::decode(&bytes))
        .map_err(access_error)?;
    let staged = owner["staging"]
        .as_str()
        .filter(|name| name.strip_prefix(".output-").is_some_and(local::uuid))
        .ok_or_else(output_snapshot_integrity)?;
    let inventory_sha256 = owner["inventory_sha256"]
        .as_str()
        .filter(|digest| digest.len() == 64 && local::lower_hex(digest))
        .ok_or_else(output_snapshot_integrity)?;
    let snapshot = directory_at(job, if published { OUTPUT_SNAPSHOT } else { staged })
        .map_err(access_error)?;
    if owner != output_snapshot_owner(staged, &snapshot, inventory_sha256).map_err(access_error)?
        || snapshot
            .read_data(OUTPUT_SNAPSHOT_MARKER, 64)
            .map_err(access_error)?
            != staged.as_bytes()
    {
        return Err(output_snapshot_integrity());
    }
    let inventory_error = |error| snapshot_read_error(error, output_tree_integrity);
    let bytes = snapshot
        .read_data("inventory.json", data_tree::MAX_INVENTORY_JSON_BYTES)
        .map_err(inventory_error)?;
    if local::hash(&bytes) != inventory_sha256 {
        return Err(output_tree_integrity());
    }
    let inventory = local::decode(&bytes).map_err(inventory_error)?;
    let snapshot = if published {
        snapshot
    } else {
        install_output_snapshot(job, staged, &snapshot)?
    };
    Ok((snapshot, inventory))
}

fn output_tree_integrity() -> Error {
    Error::new(
        1,
        "integrity_error",
        "The saved output tree does not match the worker's frozen inventory",
    )
}

fn result_delivery_error(mut error: Error) -> Error {
    error.retryable |= error.local_io_failure;
    error
}

fn snapshot_read_error(error: Error, integrity: fn() -> Error) -> Error {
    if error.local_io_failure {
        return result_delivery_error(error);
    }
    integrity()
}

fn open_frozen_output_tree(snapshot: &Dir, expected: &[data_tree::Entry<'_>]) -> Result<Dir> {
    let access_error = |error| snapshot_read_error(error, output_tree_integrity);
    let bytes = directory_at(snapshot, "bytes").map_err(access_error)?;
    let names = bytes.names().map_err(access_error)?;
    let observed = SnapshotPlan::inspect(&bytes, &names).map_err(access_error)?;
    if !observed.matches_inventory(expected) {
        return Err(output_tree_integrity());
    }
    Ok(bytes)
}

fn verify_frozen_output_files(
    bytes: &Dir,
    inventory: &[data_tree::Entry<'_>],
    retry: transfer::Retry<'_>,
) -> Result<Vec<Option<Stat>>> {
    let access_error = |error| snapshot_read_error(error, output_tree_integrity);
    inventory
        .iter()
        .map(|entry| {
            let Some(file) = &entry.file else {
                return Ok(None);
            };
            let (parent, name) = split(entry.path);
            let folder = directory_at(bytes, parent).map_err(access_error)?;
            let source = folder.data_file(name).map_err(access_error)?;
            let identity = transfer::verified_fingerprint(
                &folder,
                name,
                source,
                file.size,
                file.digest,
                retry,
            )?
            .ok_or_else(output_tree_integrity)?;
            Ok(Some(identity))
        })
        .collect()
}

fn report_output_limit(
    snapshot: &Dir,
    result: &mut Value,
    run: &str,
    emit: impl FnOnce(&str),
) -> Result<()> {
    let Some(warning) = result
        .as_object_mut()
        .ok_or_else(output_snapshot_integrity)?
        .remove("limit_warning")
    else {
        return Ok(());
    };
    let summary = warning.as_str().ok_or_else(output_snapshot_integrity)?;
    if !snapshot
        .stat(output_tree::OMISSIONS)?
        .as_ref()
        .is_some_and(local::regular)
    {
        return Err(output_snapshot_integrity());
    }
    if snapshot.stat(OUTPUT_WARNING_REPORTED)?.is_none() {
        let path = snapshot.path.join(output_tree::OMISSIONS);
        emit(&format!(
            "Run {run} {} Private diagnostics {}",
            terminal_line(summary),
            terminal_line(&path.to_string_lossy())
        ));
        let _ = snapshot.write_new(OUTPUT_WARNING_REPORTED, b"", PRIVATE);
    }
    Ok(())
}

fn publish_outputs(
    worker: &Worker,
    release: &Release,
    job: &Dir,
    assignment: &Value,
    prepared: Option<&Value>,
) -> Result<(Value, bool)> {
    let run = required_id(&assignment["run"], "run_id")?;
    let mut captured = false;
    let (snapshot, mut result) = open_output_snapshot(job, prepared.is_some(), |snapshot| {
        captured = true;
        snapshot_outputs(release, job, snapshot, assignment)
    })?;
    report_output_limit(&snapshot, &mut result, run, |warning| {
        eprintln!("{warning}")
    })?;
    let inventory = data_tree::inventory(&result["entries"], false)?;
    let bytes = open_frozen_output_tree(&snapshot, &inventory)?;
    let retry = transfer::Retry::worker(worker.transfer_authority());
    let verified = (!captured && prepared.is_none())
        .then(|| verify_frozen_output_files(&bytes, &inventory, retry))
        .transpose()?;
    if let Some(prepared) = prepared {
        let expected = data_tree::inventory(&prepared["entries"], true)?;
        if prepared["complete"] != result["complete"]
            || expected.len() != inventory.len()
            || expected.iter().zip(&inventory).any(|(saved, frozen)| {
                saved.path != frozen.path
                    || saved.file.as_ref().map(|file| (file.size, file.digest))
                        != frozen.file.as_ref().map(|file| (file.size, file.digest))
            })
        {
            return Err(Error::corruption());
        }
    }
    let uploads = if prepared.is_some() {
        directory_at(job, "uploads")?
    } else {
        job.ensure_data_directory("uploads")?
    };
    let slots = release.manifest["outputs"]
        .as_object()
        .ok_or_else(|| Error::invalid("Invalid output declarations"))?;
    let assigned = required_id(assignment, "assignment_id")?;
    let mut pairs = Vec::new();
    let mut restored = false;
    for (index, entry) in inventory.iter().enumerate() {
        let Some(file) = &entry.file else { continue };
        let (parent, name) = split(entry.path);
        let reservation = json!({"target": {"kind": "output", "run_id": run, "assignment_id": assigned},
                                 "size": file.size, "sha256": file.digest});
        let key_name = output_upload_name(slots, entry.path)?;
        let expected_blob = prepared
            .map(|manifest| required_id(&manifest["entries"][index], "blob_id"))
            .transpose()?;
        let key = if expected_blob.is_some() {
            let saved = uploads.json(&key_name)?;
            if saved["request"] != reservation {
                return Err(Error::corruption());
            }
            required_id(&saved, "idempotency_key")?.to_owned()
        } else {
            saved_key(&uploads, &key_name, &reservation)?
        };
        let source = directory_at(&bytes, parent)
            .and_then(|folder| folder.data_file(name))
            .map_err(|error| snapshot_read_error(error, output_tree_integrity))?;
        if let Some(identity) = verified
            .as_ref()
            .and_then(|entries| entries[index].as_ref())
            && !local::same_file(identity, &fstat(&source).map_err(io::Error::from)?)
        {
            return Err(output_tree_integrity());
        }
        let blob = transfer::upload(
            |method, path| worker.transfer_request(method, path),
            &key,
            &reservation,
            source,
            &uploads,
            expected_blob,
            retry,
        )?;
        restored |= blob.restored;
        pairs.push((index, blob.id));
    }
    for (index, blob) in pairs {
        result["entries"][index]["blob_id"] = json!(blob);
    }
    Ok((result, restored))
}

fn snapshot_pending(mut error: Error) -> Error {
    if error.code == "local_error" {
        error.retryable = true;
    }
    error
}

fn snapshot_outputs(
    release: &Release,
    job: &Dir,
    snapshot: &Dir,
    assignment: &Value,
) -> Result<Value> {
    let slots = release.manifest["outputs"]
        .as_object()
        .ok_or_else(|| Error::invalid("Invalid output declarations"))?;
    let cap = required_number(&assignment["run"], "max_output_bytes")?;
    let succeeded = assignment["run"]["state"] == "succeeded";
    let execution = job.child("execution")?;
    let mut outputs = None;
    if job.same_mount_as(&execution)?
        && let Some(stat) = execution.stat("outputs")?
        && rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::Directory
        && execution.same_mount_at("outputs", &stat)?
        && let Some(source) = execution.readable_output_directory("outputs")?
    {
        if !local::same_file(&stat, &source.identity()?) || !execution.same_mount_as(&source)? {
            return Err(Error::local("The output root changed while opening"));
        }
        outputs = Some(source);
    }
    let (mut result, limits) =
        output_tree::freeze(outputs.as_ref(), snapshot, slots, cap, succeeded)?;
    if let Some(summary) = limits.summary() {
        result["limit_warning"] = json!(summary);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::hash;

    #[test]
    fn bound_intent_and_legacy_running_journal_can_later_verify_the_original_terminal_outcome() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let assignment = json!({
            "assignment_id": local::unique(),
            "digest": "a".repeat(64),
            "run": {"run_id": local::unique(), "version_id": local::unique(), "state": "unknown"},
        });
        job.write_json("assignment.json", &assignment).unwrap();
        let lease = local::unique();
        let mut launch = json!({
            "schema_version": 1,
            "assignment_id": assignment["assignment_id"],
            "digest": assignment["digest"],
            "run_id": assignment["run"]["run_id"],
            "started_at": "2026-12-16T10:00:00Z",
            "supervisor_pid": std::process::id(),
            "state": "intent",
        });

        for state in ["intent", "running"] {
            launch["state"] = json!(state);
            job.write_json("launch.json", &launch).unwrap();
            assert!(matches!(
                recovery_source(&job, &assignment, &lease).unwrap(),
                Some(ExecutionSource::BoundJournal)
            ));
            assert!(!bound_launch_ready(&job, &launch, &assignment).unwrap());
            assert!(job.stat(UNPROVEN_EXECUTION).unwrap().is_none());
        }

        launch["state"] = json!("succeeded");
        launch["finished_at"] = json!("2026-12-16T10:01:00Z");
        job.write_json("launch.json", &launch).unwrap();
        assert!(matches!(
            recovery_source(&job, &assignment, &lease).unwrap(),
            Some(ExecutionSource::BoundJournal)
        ));
        assert!(bound_launch_ready(&job, &launch, &assignment).unwrap());

        let mut other_launch = launch.clone();
        other_launch["assignment_id"] = json!(local::unique());
        job.write_json("launch.json", &other_launch).unwrap();
        assert!(recovery_source(&job, &assignment, &lease).is_err());
        assert!(bound_launch_ready(&job, &other_launch, &assignment).is_err());

        UnprovenExecution::save(&job, &assignment).unwrap();
        job.write_json("launch.json", &launch).unwrap();
        assert!(
            recovery_source(&job, &assignment, &lease)
                .unwrap()
                .is_none()
        );
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn execution_budget_uses_the_confirmed_deadline_once_while_running() {
        let deadline = "2026-12-16T10:00:05Z";
        let at = OffsetDateTime::parse(deadline, &Rfc3339).unwrap();
        let mut run = json!({
            "state": "running",
            "execution_budget": {"deadline": deadline, "requested_at": null},
        });
        assert!(!execution_budget_due(&run, at - Duration::from_secs(1)));
        assert!(execution_budget_due(&run, at));
        run["state"] = json!("unknown");
        assert!(!execution_budget_due(&run, at));
        run["state"] = json!("running");
        run["execution_budget"]["requested_at"] = json!(deadline);
        assert!(!execution_budget_due(&run, at + Duration::from_secs(1)));
    }

    #[test]
    fn passive_supervision_requires_the_bound_lock_to_remain_held() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let mut launch = json!({"state": "running", "supervisor_pid": std::process::id()});
        assert!(!matched_live_supervisor(&job, &launch).unwrap());

        let original_lock = job.lock(SUPERVISOR_LOCK).unwrap();
        assert!(!matched_live_supervisor(&job, &launch).unwrap());
        launch["supervisor_lock"] = local_lock_identity(&fstat(&original_lock).unwrap());
        assert!(matched_live_supervisor(&job, &launch).unwrap());
        job.rename(SUPERVISOR_LOCK, &job, "replaced.lock").unwrap();
        let replacement_lock = job.lock(SUPERVISOR_LOCK).unwrap();
        assert!(!matched_live_supervisor(&job, &launch).unwrap());
        launch["supervisor_lock"] = local_lock_identity(&fstat(&replacement_lock).unwrap());
        drop(replacement_lock);
        assert!(!matched_live_supervisor(&job, &launch).unwrap());

        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn expired_quarantine_blocks_drain_without_freeing_its_original_slot() {
        let settled = local::unique();
        let unresolved = local::unique();
        let mut recovered = RecoveredJobs::default();

        recovered.retain_expired_unproven(
            &settled,
            UnprovenExecution {
                occupies_slot: false,
                delivered: true,
            },
        );
        assert!(recovered.expired_unsettled.is_none());
        assert!(recovered.unsettled.is_empty());
        recovered.retain_expired_unproven(
            &unresolved,
            UnprovenExecution {
                occupies_slot: true,
                delivered: false,
            },
        );

        assert_eq!(recovered.unproven_slots, 1);
        assert!(recovered.resumable.is_empty());
        assert!(recovered.unsettled.is_empty());
        let error = expired_unsettled_drain(recovered.expired_unsettled.as_deref().unwrap());
        assert_eq!(error.status, 1);
        assert_eq!(error.code, "drain_unsettled");
        assert!(error.message.contains(&unresolved));
    }

    #[test]
    fn expired_bound_terminal_evidence_frees_the_slot_and_keeps_delivery_unsettled() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let run = local::unique();
        let assignment_id = local::unique();
        let assignment = drain_test_assignment(&run, &assignment_id);
        let receipt = json!({"run_id": run, "assignment_id": assignment_id});
        let mut launch = json!({
            "schema_version": 1,
            "run_id": run,
            "assignment_id": assignment_id,
            "digest": assignment["digest"],
            "state": "succeeded",
            "finished_at": "2026-01-01T00:00:00Z",
        });
        job.write_json("assignment.json", &assignment).unwrap();
        job.write_json("launch.json", &launch).unwrap();
        assert!(!recovered_delivery_receipt(&job, &run).unwrap());

        let mut wrong_receipt = receipt.clone();
        wrong_receipt["assignment_id"] = json!(local::unique());
        job.write_json("delivered.json", &wrong_receipt).unwrap();
        assert!(!recovered_delivery_receipt(&job, &run).unwrap());

        let lease = local::unique();
        let mut recovered = RecoveredJobs::default();
        reconcile_expired_local_execution(&job, &assignment, &lease, &mut recovered).unwrap();
        assert_eq!(recovered.expired_unsettled.as_deref(), Some(run.as_str()));
        assert_eq!(recovered.unproven_slots, 0);
        assert!(recovered.resumable.is_empty());
        assert_eq!(job.live_json("launch.json").unwrap(), launch);
        assert_eq!(job.live_json("assignment.json").unwrap(), assignment);
        assert_eq!(job.live_json("delivered.json").unwrap(), wrong_receipt);
        assert!(job.stat(UNPROVEN_EXECUTION).unwrap().is_none());

        job.write_json("delivered.json", &receipt).unwrap();
        assert!(recovered_delivery_receipt(&job, &run).unwrap());

        job.remove_file("delivered.json").unwrap();
        let mut delivered = delivered_test_assignment(assignment.clone());
        delivered["run"]["state"] = launch["state"].clone();
        job.write_json("assignment.json", &delivered).unwrap();
        let mut recovered = RecoveredJobs::default();
        reconcile_expired_local_execution(&job, &delivered, &lease, &mut recovered).unwrap();
        assert!(recovered.expired_unsettled.is_none());
        assert_eq!(recovered.unproven_slots, 0);

        launch["digest"] = json!(hash(b"unrelated release"));
        job.write_json("launch.json", &launch).unwrap();
        job.write_json("assignment.json", &assignment).unwrap();
        let mut recovered = RecoveredJobs::default();
        reconcile_expired_local_execution(&job, &assignment, &lease, &mut recovered).unwrap();
        assert_eq!(recovered.expired_unsettled.as_deref(), Some(run.as_str()));
        assert_eq!(recovered.unproven_slots, 1);
        assert!(job.stat(UNPROVEN_EXECUTION).unwrap().is_some());
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn expired_prelaunch_refusal_frees_the_slot_and_keeps_delivery_unsettled() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let run = local::unique();
        let lease = local::unique();
        let predecessor = local::unique();
        let mut assignment = drain_test_assignment(&run, &local::unique());
        assignment["run"]["state"] = json!("queued");
        assignment["run"]["share"] = json!(format!("sh_{}", "a".repeat(32)));
        assignment["revision"] = json!(0);
        job.write_json("assignment.json", &assignment).unwrap();
        let refusal = prelaunch_refusal(&job, &assignment, &predecessor).unwrap();
        job.write_json("prelaunch-refusal.json", &refusal).unwrap();
        assert_eq!(
            unstarted_refusal(&job, &assignment, &lease).unwrap(),
            Some(refusal.clone()),
        );

        let mut recovered = RecoveredJobs::default();
        reconcile_expired_local_execution(&job, &assignment, &lease, &mut recovered).unwrap();
        assert_eq!(recovered.expired_unsettled.as_deref(), Some(run.as_str()));
        assert_eq!(recovered.unproven_slots, 0);
        assert!(recovered.resumable.is_empty());
        assert_eq!(job.live_json("assignment.json").unwrap(), assignment);
        assert_eq!(job.live_json("prelaunch-refusal.json").unwrap(), refusal);
        assert_eq!(
            job.names().unwrap(),
            ["assignment.json", "prelaunch-refusal.json"]
        );
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    fn expiry_response(status: u16) -> Error {
        Error::service(
            status,
            &json!({"code": "run_expired", "request_id": local::unique()}),
        )
    }

    fn drain_test_assignment(run_id: &str, assignment_id: &str) -> Value {
        json!({
            "assignment_id": assignment_id,
            "digest": hash(b"release"),
            "submission": {"parameters": {"x": 1}},
            "run": {"run_id": run_id, "state": "unknown", "logs_closed": false, "result": null},
        })
    }

    fn delivered_test_assignment(mut assignment: Value) -> Value {
        assignment["run"]["state"] = json!("failed");
        assignment["run"]["logs_closed"] = json!(true);
        assignment["run"]["result"] = json!({"complete": false, "entries": []});
        assignment
    }

    #[test]
    fn draining_checks_only_unconfirmed_delivery_omitted_from_the_snapshot() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let runs = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let pending = local::unique();
        let pending_assignment = local::unique();
        let omitted = local::unique();
        let omitted_assignment = local::unique();
        let job = runs.mkdir(&omitted).unwrap();
        let assignment = drain_test_assignment(&omitted, &omitted_assignment);
        job.write_json("assignment.json", &assignment).unwrap();
        let snapshot = BTreeSet::from([pending.clone()]);
        let mut unconfirmed = BTreeMap::from([(pending.clone(), pending_assignment.clone())]);
        thread::scope(|scope| {
            let task = RunTask {
                run_id: omitted.clone(),
                version_id: local::unique(),
                assignment_id: omitted_assignment.clone(),
                delivery: UnlistedDelivery::Pending,
                progress: Arc::new(RunProgress {
                    occupied: AtomicBool::new(false),
                    settling: AtomicBool::new(false),
                }),
                thread: scope.spawn(|| Ok(false)),
            };
            task.finish(&runs, &mut unconfirmed, &mut 0).unwrap();
        });
        assert_eq!(unconfirmed.get(&omitted), Some(&omitted_assignment));

        reconcile_unlisted_delivery(&runs, &snapshot, &mut unconfirmed, |run| {
            assert_eq!(run, omitted);
            Err(expiry_response(503))
        })
        .unwrap();
        assert_eq!(unconfirmed.len(), 2);

        let error = reconcile_unlisted_delivery(&runs, &snapshot, &mut unconfirmed, |run| {
            assert_eq!(run, omitted);
            Err(expiry_response(410))
        })
        .unwrap_err();
        assert_eq!(error.code, "drain_unsettled");
        assert!(error.message.contains(&omitted));
        assert_eq!(unconfirmed.len(), 2);

        let delivered = delivered_test_assignment(assignment);
        let mut other = delivered.clone();
        other["submission"]["parameters"]["x"] = json!(2);
        let error = reconcile_unlisted_delivery(&runs, &snapshot, &mut unconfirmed, |run| {
            assert_eq!(run, omitted);
            Ok(other.clone())
        })
        .unwrap_err();
        assert_eq!(error.code, "integrity_error");
        assert_eq!(unconfirmed.len(), 2);

        reconcile_unlisted_delivery(&runs, &snapshot, &mut unconfirmed, |run| {
            assert_eq!(run, omitted);
            Ok(delivered.clone())
        })
        .unwrap();
        assert_eq!(unconfirmed, BTreeMap::from([(pending, pending_assignment)]));
        std::fs::remove_dir_all(&runs.path).unwrap();
    }

    #[test]
    fn an_unlisted_active_run_requires_exact_service_delivery() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let run = local::unique();
        let assignment = local::unique();
        let current = drain_test_assignment(&run, &assignment);
        job.write_json("assignment.json", &current).unwrap();
        let inspect =
            |current: &Value| unlisted_delivery(&job, &run, &assignment, || Ok(current.clone()));
        assert_eq!(inspect(&current).unwrap(), UnlistedDelivery::Pending);

        let current = delivered_test_assignment(current);
        for field in [
            "/run/run_id",
            "/assignment_id",
            "/digest",
            "/submission/parameters/x",
        ] {
            let mut other = current.clone();
            *other.pointer_mut(field).unwrap() = json!(local::unique());
            assert_eq!(
                inspect(&other).unwrap_err().code,
                "integrity_error",
                "{field}"
            );
        }

        for error in [
            expiry_response(409),
            expiry_response(410).before_operation(),
            Error::service(410, &json!({"code": "run_expired"})),
        ] {
            let observed = unlisted_delivery(&job, &run, &assignment, || Err(error)).unwrap_err();
            assert_eq!(observed.code, "run_expired");
        }

        let mut malformed = current.clone();
        malformed["run"]["result"]["entries"] = Value::Null;
        inspect(&malformed).unwrap_err();
        assert!(!recovered_delivery_receipt(&job, &run).unwrap());

        job.write_json(PREPARED_RESULT, &json!({"complete": true, "entries": []}))
            .unwrap();
        assert_eq!(inspect(&current).unwrap_err().code, "integrity_error");
        assert!(!recovered_delivery_receipt(&job, &run).unwrap());

        job.write_json(PREPARED_RESULT, &current["run"]["result"])
            .unwrap();
        let mut launch = json!({
            "schema_version": 1,
            "run_id": run,
            "assignment_id": assignment,
            "digest": current["digest"],
            "state": "running",
            "finished_at": null,
        });
        job.write_json("launch.json", &launch).unwrap();
        assert_eq!(inspect(&current).unwrap(), UnlistedDelivery::Confirmed);
        assert!(!recovered_delivery_receipt(&job, &run).unwrap());

        launch["state"] = json!("succeeded");
        launch["finished_at"] = json!("2026-01-01T00:00:00Z");
        job.write_json("launch.json", &launch).unwrap();
        inspect(&current).unwrap_err();
        assert!(!recovered_delivery_receipt(&job, &run).unwrap());

        launch["state"] = current["run"]["state"].clone();
        launch["finished_at"] = json!("invalid");
        job.write_json("launch.json", &launch).unwrap();
        inspect(&current).unwrap_err();
        assert!(!recovered_delivery_receipt(&job, &run).unwrap());

        launch["finished_at"] = json!("2026-01-01T00:00:00Z");
        job.write_json("launch.json", &launch).unwrap();
        assert_eq!(inspect(&current).unwrap(), UnlistedDelivery::Confirmed);
        assert!(recovered_delivery_receipt(&job, &run).unwrap());
        assert_eq!(
            unlisted_delivery(&job, &run, &assignment, || panic!(
                "receipt survives restart"
            ))
            .unwrap(),
            UnlistedDelivery::Confirmed,
        );
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn an_unlisted_active_run_checks_for_concurrent_delivery_at_expiry() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let run = local::unique();
        let assignment = local::unique();
        let expired = || Err(expiry_response(410));

        job.write_json(
            "delivered.json",
            &json!({"run_id": run, "assignment_id": local::unique()}),
        )
        .unwrap();
        assert_eq!(
            unlisted_delivery(&job, &run, &assignment, expired).unwrap(),
            UnlistedDelivery::Expired,
        );
        assert_eq!(
            unlisted_delivery(&job, &run, &assignment, || {
                job.write_json(
                    "delivered.json",
                    &json!({"run_id": run, "assignment_id": assignment}),
                )?;
                expired()
            })
            .unwrap(),
            UnlistedDelivery::Confirmed,
        );
        assert_eq!(
            unlisted_delivery(&job, &run, &assignment, || {
                panic!("already acknowledged delivery does not require inspection")
            })
            .unwrap(),
            UnlistedDelivery::Confirmed,
        );
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn active_expiry_waits_for_a_settling_task_and_checks_its_durable_receipt() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let runs = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        for (occupied, settling, delivered) in [
            (true, false, false),
            (false, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let run = local::unique();
            let assignment = local::unique();
            let job = runs.mkdir(&run).unwrap();
            thread::scope(|scope| {
                let (resume, paused) = mpsc::channel();
                let job_ref = &job;
                let receipt = json!({"run_id": run, "assignment_id": assignment});
                let mut task = RunTask {
                    run_id: run.clone(),
                    version_id: local::unique(),
                    assignment_id: assignment.clone(),
                    delivery: UnlistedDelivery::Pending,
                    progress: Arc::new(RunProgress {
                        occupied: AtomicBool::new(occupied),
                        settling: AtomicBool::new(settling),
                    }),
                    thread: scope.spawn(move || {
                        paused.recv().unwrap();
                        if delivered {
                            job_ref.write_json("delivered.json", &receipt)?;
                        }
                        Ok(delivered)
                    }),
                };
                let expiry = task.check_unlisted_delivery(&job, |_| Err(expiry_response(410)));
                assert!(!task.thread.is_finished());
                assert!(!acknowledged_delivery(&job, &run, &assignment).unwrap());
                resume.send(()).unwrap();
                if !settling {
                    assert_eq!(expiry.unwrap_err().code, "drain_unsettled");
                    return;
                }
                expiry.unwrap();
                let finish = task.finish(&runs, &mut BTreeMap::new(), &mut 0);
                if delivered {
                    finish.unwrap();
                    assert!(acknowledged_delivery(&job, &run, &assignment).unwrap());
                } else {
                    assert_eq!(finish.unwrap_err().code, "drain_unsettled");
                }
            });
        }
        std::fs::remove_dir_all(&runs.path).unwrap();
    }

    #[test]
    fn quarantine_retains_the_original_slot_and_preserves_a_known_terminal_delivery() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let assignment = json!({
            "assignment_id": local::unique(),
            "digest": "a".repeat(64),
            "run": {"run_id": local::unique(), "version_id": local::unique(), "state": "unknown"},
        });

        let state = UnprovenExecution::save(&job, &assignment).unwrap();
        let mut pending = RecoveredJobs::default();
        pending.retain_unproven(&assignment, state).unwrap();
        assert_eq!(pending.unproven_slots, 1);
        assert_eq!(pending.unsettled.len(), 1);
        assert!(pending.resumable.is_empty());
        assert!(job.stat("launch.json").unwrap().is_none());

        let mut unrelated = assignment.clone();
        unrelated["assignment_id"] = json!(local::unique());
        assert!(UnprovenExecution::load(&job, &unrelated).is_err());
        let mut finished = assignment.clone();
        finished["run"]["state"] = json!("failed");
        finished["run"]["logs_closed"] = json!(true);
        finished["run"]["result"] = json!({"complete": false, "entries": []});
        let state = UnprovenExecution::save(&job, &finished).unwrap();
        assert!(!state.occupies_slot && state.delivered);
        assert!(UnprovenExecution::save(&job, &assignment).is_err());
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn retained_closed_assignment_requires_proof_that_execution_never_started() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let assignment = json!({
            "assignment_id": Uuid::new_v4(),
            "digest": hash(b"release"),
            "revision": 0,
            "run": {"run_id": Uuid::new_v4(), "share": "example/meter",
                "state": "queued", "started_at": null, "finished_at": null, "recovery": null},
        });
        job.write_json("assignment.json", &assignment).unwrap();
        let lease = Uuid::new_v4().to_string();
        let mut closed = assignment.clone();
        closed["run"]["state"] = json!("unknown");
        closed["run"]["recovery"] = json!({"reason": "execution_or_delivery",
            "deadline": "2026-01-01T00:00:00Z", "closed_at": "2026-01-01T00:00:01Z"});

        let unresolved = check_retained_local_execution(&job, &closed, &lease);
        assert!(matches!(unresolved, Err(error) if error.message == invalid_prelaunch().message));
        assert_eq!(job.names().unwrap(), ["assignment.json"]);
        assert_eq!(job.json("assignment.json").unwrap(), assignment);

        let predecessor = Uuid::new_v4().to_string();
        let mut refusal = prelaunch_refusal(&job, &assignment, &predecessor).unwrap();
        refusal["queued_revision"] = json!(1);
        job.write_json("prelaunch-refusal.json", &refusal).unwrap();
        check_retained_local_execution(&job, &closed, &lease).unwrap();
        assert_eq!(
            job.names().unwrap(),
            ["assignment.json", "prelaunch-refusal.json"]
        );
        assert_eq!(job.json("assignment.json").unwrap(), assignment);
        assert_eq!(job.json("prelaunch-refusal.json").unwrap(), refusal);
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn result_delivery_retries_temporary_storage_failures() {
        use rustix::io::Errno;
        let filesystem_error =
            |error: Errno| Error::from(std::io::Error::from_raw_os_error(error.raw_os_error()));
        let temporary = result_delivery_error(filesystem_error(Errno::IO));
        assert_eq!(temporary.code, "local_error");
        assert!(temporary.retryable());

        let missing = result_delivery_error(filesystem_error(Errno::NOENT));
        assert!(!missing.retryable());
        let corrupt = result_delivery_error(Error::corruption());
        assert_eq!(corrupt.code, "integrity_error");
        assert!(!corrupt.retryable());

        let conflict = Error::service(409, &json!({"code": "blob_conflict", "retryable": false}));
        let conflict = result_delivery_error(conflict);
        assert_eq!(conflict.code, "blob_conflict");
        assert!(!conflict.retryable());
        let unavailable = Error::service(503, &json!({"code": "unavailable", "retryable": true}));
        let unavailable = result_delivery_error(unavailable);
        assert_eq!(unavailable.code, "unavailable");
        assert!(unavailable.retryable());
    }

    #[test]
    fn reopened_output_inventory_rechecks_bytes_and_empty_directories() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let root = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let bytes = root.mkdir("bytes").unwrap();
        bytes.mkdir("empty").unwrap();
        bytes.write_new("report", b"data", PRIVATE).unwrap();
        let inventory = json!([
            {"kind": "directory", "path": "empty"},
            {"kind": "file", "path": "report", "size": 4, "sha256": hash(b"data")},
        ]);
        let expected = data_tree::inventory(&inventory, false).unwrap();
        assert!(
            open_frozen_output_tree(&root, &expected)
                .unwrap()
                .same_directory(&bytes)
                .unwrap()
        );
        let changed_bytes = |payload: &[u8]| {
            std::fs::write(bytes.path.join("report"), payload).unwrap();
            let reopened = open_frozen_output_tree(&root, &expected).unwrap();
            verify_frozen_output_files(&reopened, &expected, transfer::Retry::default())
        };
        assert!(matches!(changed_bytes(b"evil"), Err(error) if error.code == "integrity_error"));
        assert!(changed_bytes(b"data").unwrap()[1].is_some());
        std::fs::remove_dir(bytes.path.join("empty")).unwrap();
        let missing = open_frozen_output_tree(&root, &expected);
        bytes.write_new("empty", b"", PRIVATE).unwrap();
        let wrong_kind = open_frozen_output_tree(&root, &expected);
        std::fs::remove_dir_all(&root.path).unwrap();
        assert!(matches!(missing, Err(error) if error.code == "integrity_error"));
        assert!(matches!(wrong_kind, Err(error) if error.code == "integrity_error"));
    }

    #[test]
    fn snapshot_reads_keep_storage_failures_retryable() {
        use rustix::io::Errno;
        let filesystem_error =
            |error: Errno| Error::from(std::io::Error::from_raw_os_error(error.raw_os_error()));
        for error in [Errno::IO, Errno::STALE] {
            let pending = snapshot_read_error(filesystem_error(error), output_snapshot_integrity);
            assert!(pending.retryable());
            assert_eq!(pending.code, "local_error");
        }
        for error in [Errno::NOENT, Errno::NOTDIR, Errno::LOOP] {
            let invalid = snapshot_read_error(filesystem_error(error), output_snapshot_integrity);
            assert!(!invalid.retryable());
            assert_eq!(invalid.code, "integrity_error");
        }
    }

    #[test]
    fn output_snapshot_reentry_requires_a_local_ownership_record() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let inventory = json!({"complete": true, "entries": []});
        let rejected = ["missing", "stale", "missing-marker"].map(|state| {
            let job = parent.mkdir(state).unwrap();
            let snapshot = job.mkdir(OUTPUT_SNAPSHOT).unwrap();
            snapshot.write_json("inventory.json", &inventory).unwrap();
            if state == "stale" {
                let staging = format!(".output-{}", local::unique());
                let previous = job.mkdir(&staging).unwrap();
                record_output_snapshot(&job, &staging, &previous, &inventory).unwrap();
            } else if state == "missing-marker" {
                let staging = format!(".output-{}", local::unique());
                let digest = hash(&canonical(&inventory).unwrap());
                job.write_private_file(
                    OUTPUT_SNAPSHOT_OWNER,
                    &canonical(&output_snapshot_owner(&staging, &snapshot, &digest).unwrap())
                        .unwrap(),
                )
                .unwrap();
            }
            let result = open_output_snapshot(&job, false, |_| {
                panic!("a saved snapshot must not be recaptured")
            });
            assert!(snapshot.stat("inventory.json").unwrap().is_some());
            matches!(result, Err(error) if error.code == "integrity_error")
        });
        std::fs::remove_dir_all(&parent.path).unwrap();
        assert_eq!(rejected, [true, true, true]);
    }

    #[test]
    fn output_snapshot_reentry_resumes_the_recorded_capture() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let source = parent.mkdir("source").unwrap();
        source.write_new("omitted", b"x", PRIVATE).unwrap();
        let slots = json!({"omitted": {"required": false}});
        for state in ["published", "staged"] {
            let job = parent.mkdir(state).unwrap();
            let capture = |snapshot: &Dir| -> Result<Value> {
                let (mut result, limits) = output_tree::freeze(
                    Some(&source),
                    snapshot,
                    slots.as_object().unwrap(),
                    0,
                    true,
                )?;
                result["limit_warning"] = json!(limits.summary());
                Ok(result)
            };
            let original = if state == "published" {
                open_output_snapshot(&job, false, capture).unwrap().0
            } else {
                let staging = format!(".output-{}", local::unique());
                let snapshot = job.mkdir(&staging).unwrap();
                let captured = capture(&snapshot).unwrap();
                record_output_snapshot(&job, &staging, &snapshot, &captured).unwrap();
                snapshot
            };
            let reopened_job = Dir::open(&job.path, false).unwrap();
            let (resumed, mut saved_inventory) = open_output_snapshot(&reopened_job, false, |_| {
                panic!("a recorded snapshot must not be recaptured")
            })
            .unwrap();
            assert!(resumed.same_directory(&original).unwrap());
            assert_eq!(resumed.path, job.path.join(OUTPUT_SNAPSHOT));
            let mut repeated = saved_inventory.clone();
            let mut emitted = Vec::new();
            report_output_limit(&resumed, &mut saved_inventory, "known-run", |line| {
                emitted.push(line.to_owned());
            })
            .unwrap();
            report_output_limit(&resumed, &mut repeated, "known-run", |line| {
                emitted.push(line.to_owned());
            })
            .unwrap();
            assert_eq!(saved_inventory, json!({"complete": false, "entries": []}));
            assert_eq!(emitted.len(), 1);
            assert!(emitted[0].starts_with("Run known-run reached the output limits (0 bytes)."));
            assert!(
                emitted[0].ends_with(resumed.path.join(output_tree::OMISSIONS).to_str().unwrap())
            );
            assert_eq!(
                local::decode(&resumed.read_data(output_tree::OMISSIONS, 512).unwrap()).unwrap(),
                json!({"path":"omitted", "reason":"byte_limit"})
            );
            assert_eq!(
                job.names().unwrap(),
                [OUTPUT_SNAPSHOT, OUTPUT_SNAPSHOT_OWNER]
            );
        }
        std::fs::remove_dir_all(&parent.path).unwrap();
    }

    #[test]
    fn output_snapshot_reentry_requires_the_recorded_inventory() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let inventory = json!({"complete": true, "entries": []});
        let (snapshot, _) = open_output_snapshot(&job, false, |snapshot| {
            snapshot.mkdir("bytes")?;
            Ok(inventory.clone())
        })
        .unwrap();
        snapshot
            .write_json("inventory.json", &json!({"complete": false, "entries": []}))
            .unwrap();
        let changed = open_output_snapshot(&job, false, |_| {
            panic!("a recorded snapshot must not be recaptured")
        });
        snapshot.write_json("inventory.json", &inventory).unwrap();
        let corrected = open_output_snapshot(&job, false, |_| {
            panic!("a recorded snapshot must not be recaptured")
        });
        std::fs::remove_dir_all(&job.path).unwrap();
        assert!(matches!(changed, Err(error) if error.code == "integrity_error"));
        let (restored, restored_inventory) = corrected.unwrap();
        assert!(restored.same_directory(&snapshot).unwrap());
        assert_eq!(restored_inventory, inventory);
    }

    #[test]
    fn output_snapshot_rejects_replaced_staging_directory() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let replacement = job.mkdir("replacement").unwrap();
        replacement
            .write_new("untouched", b"sentinel", PRIVATE)
            .unwrap();
        let result = freeze_output_snapshot(&job, |staging| {
            let name = staging.path.file_name().unwrap().to_str().unwrap();
            staging.write_new("owned", b"captured", PRIVATE)?;
            job.rename(name, &job, "displaced")?;
            job.rename("replacement", &job, name)?;
            Ok(json!({"complete": true, "entries": []}))
        });
        assert!(result.is_err());
        assert!(job.stat("output-snapshot").unwrap().is_none());
        assert_eq!(replacement.names().unwrap(), ["untouched"]);
        assert_eq!(replacement.read("untouched", 8).unwrap(), b"sentinel");
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn output_snapshot_does_not_replace_an_existing_directory() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let mut existing = None;
        let result = freeze_output_snapshot(&job, |staging| {
            staging.write_new("owned", b"captured", PRIVATE)?;
            existing = Some(job.mkdir("output-snapshot")?);
            Ok(json!({"complete": true, "entries": []}))
        });
        assert!(result.is_err());
        let published = job.child("output-snapshot").unwrap();
        assert!(published.same_directory(&existing.unwrap()).unwrap());
        assert!(published.names().unwrap().is_empty());
        assert_eq!(job.names().unwrap(), ["output-snapshot"]);
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn optional_outputs_keep_legacy_declaration_keys() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let uploads = Dir::open(&parent, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let outputs = json!({"absent": {"required": false}, "second": {}, "third": {}});
        let slots = outputs.as_object().unwrap();
        let reservation = json!({"size": 1, "sha256": hash(b"x")});
        let second = saved_key(&uploads, "1.json", &reservation).unwrap();
        let third = saved_key(&uploads, "2.json", &reservation).unwrap();
        assert_ne!(second, third);
        assert_eq!(
            saved_key(
                &uploads,
                &output_upload_name(slots, "second").unwrap(),
                &reservation
            )
            .unwrap(),
            second
        );
        assert_eq!(
            saved_key(
                &uploads,
                &output_upload_name(slots, "third").unwrap(),
                &reservation
            )
            .unwrap(),
            third
        );
        assert_ne!(output_upload_name(slots, "tree/second").unwrap(), "1.json");
        std::fs::remove_dir_all(&uploads.path).unwrap();
    }

    #[test]
    fn reused_worker_inputs_require_exact_paths_kinds_and_bytes() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let inputs = Dir::open(&parent, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let batch = inputs.mkdir("batch").unwrap();
        batch.mkdir("empty").unwrap();
        batch.write_new("file", b"old", PRIVATE).unwrap();
        inputs.write_new("parameters.json", b"{}", PRIVATE).unwrap();
        let inventory = json!([
            {"path":"batch", "kind":"directory"},
            {"path":"batch/empty", "kind":"directory"},
            {"path":"batch/file", "kind":"file", "size":3, "sha256":hash(b"old"), "blob_id":local::unique()}
        ]);
        let expected = assigned_inputs(&json!({"batch":{"kind":"directory"}}), &inventory).unwrap();
        let verified = verify_staged_inputs(&inputs, &expected, &json!({})).unwrap();
        batch.write_new("unlisted", b"extra", PRIVATE).unwrap();
        assert!(verify_staged_inputs(&inputs, &expected, &json!({})).is_err());
        batch.remove_file("unlisted").unwrap();
        std::fs::write(batch.path.join("file"), b"new").unwrap();
        assert_ne!(staged_input_identity(&inputs, &expected).unwrap(), verified);
        assert!(verify_staged_inputs(&inputs, &expected, &json!({})).is_err());
        std::fs::write(batch.path.join("file"), b"old").unwrap();
        let verified = verify_staged_inputs(&inputs, &expected, &json!({})).unwrap();
        batch.write_new("replacement", b"old", PRIVATE).unwrap();
        batch.rename("replacement", &batch, "file").unwrap();
        assert_ne!(staged_input_identity(&inputs, &expected).unwrap(), verified);
        std::fs::remove_dir(batch.path.join("empty")).unwrap();
        batch.write_new("empty", b"", PRIVATE).unwrap();
        assert!(verify_staged_inputs(&inputs, &expected, &json!({})).is_err());
        std::fs::remove_dir_all(&inputs.path).unwrap();
    }

    #[test]
    fn smoke_pass_requires_a_timely_flush_of_the_positive_proof() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let elapsed = Duration::from_secs(240);
        let id = local::unique();
        let digest = hash(b"staged fixture");
        assert!(!saved_trial_pass(&home, &id, &digest).unwrap());
        for budget in [120, 300] {
            let clock = TrialClock::new(Duration::from_secs(budget));
            let finished_at = clock.started_at + Duration::from_secs(90);
            let confirmed_at = clock.started_at + elapsed;
            let mut record = json!({
                "schema_version": 1, "trial_id": id, "digest": digest, "state": "intent",
                "workspace": home.path.join("execution"),
                "started_at": clock.started_at.format(&Rfc3339).unwrap(),
                "deadline": clock.deadline.format(&Rfc3339).unwrap(),
            });
            let result = persist_trial_pass(&home, &mut record, finished_at, || {
                let durable = home.json("trial.json")?;
                assert_eq!(durable["state"], "passed");
                assert_eq!(
                    durable["finished_at"],
                    finished_at.format(&Rfc3339).unwrap()
                );
                assert!(durable.get("durably_confirmed_at").is_none());
                // Before confirmation, recovery sees the same evidence it
                // would see after a crash. It refuses to certify or relaunch.
                assert_eq!(
                    saved_trial_pass(&home, &id, &digest).unwrap_err().code,
                    "trial_unknown"
                );
                clock.check_at(clock.started + elapsed, confirmed_at)?;
                Ok(confirmed_at)
            });
            let saved = home.json("trial.json").unwrap();
            if budget == 120 {
                assert_eq!(result.unwrap_err().code, "smoke_test_timeout");
                assert!(saved.get("durably_confirmed_at").is_none());
                assert_eq!(
                    saved_trial_pass(&home, &id, &digest).unwrap_err().code,
                    "trial_unknown"
                );
            } else {
                assert!(result.is_ok());
                assert_eq!(
                    saved["durably_confirmed_at"],
                    confirmed_at.format(&Rfc3339).unwrap()
                );
                assert!(saved_trial_pass(&home, &id, &digest).unwrap());
                let mut late = saved;
                late["durably_confirmed_at"] = json!(clock.deadline.format(&Rfc3339).unwrap());
                home.write_json("trial.json", &late).unwrap();
                assert_eq!(
                    saved_trial_pass(&home, &id, &digest).unwrap_err().code,
                    "trial_unknown"
                );
            }
        }
        std::fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn smoke_trial_clock_rollback_leaves_no_confirmed_proof() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let id = local::unique();
        let digest = hash(b"staged fixture");
        let clock = TrialClock::new(Duration::from_secs(120));
        let mut record = json!({
            "schema_version": 1, "trial_id": id, "digest": digest, "state": "intent",
            "workspace": job.path.join("execution"),
            "started_at": clock.started_at.format(&Rfc3339).unwrap(),
            "deadline": clock.deadline.format(&Rfc3339).unwrap(),
        });
        let finished_at = clock.started_at - Duration::from_secs(10);
        let confirmed_at = clock.started_at - Duration::from_secs(8);
        let failed = persist_trial_pass(&job, &mut record, finished_at, || {
            clock.check_at(clock.started + Duration::from_secs(8), confirmed_at)?;
            Ok(confirmed_at)
        });
        assert_eq!(failed.unwrap_err().code, "trial_unknown");
        assert_eq!(job.json("trial.json").unwrap()["state"], "passed");
        assert!(
            job.json("trial.json")
                .unwrap()
                .get("durably_confirmed_at")
                .is_none()
        );
        assert_eq!(
            saved_trial_pass(&job, &id, &digest).unwrap_err().code,
            "trial_unknown"
        );
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn smoke_trial_requires_descendants_to_leave_the_process_group() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let release = home.path.join("release");
        let mut leader = Command::new("/bin/sh")
            .args([
                "-c",
                r#"
                (i=0; while [ ! -f "$1" ] && [ "$i" -lt 200 ]; do
                    sleep 0.02
                    i=$((i + 1))
                done) &
                exit 0
            "#,
                "smoke-fixture",
            ])
            .arg(&release)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        assert!(leader.wait().unwrap().success());
        let group = Pid::from_raw(i32::try_from(leader.id()).unwrap()).unwrap();
        assert!(!trial_group_settled(group).unwrap());
        let timeout = || {
            Err(Error::new(
                1,
                "smoke_test_timeout",
                "Controlled evaluation deadline",
            ))
        };
        assert_eq!(
            wait_for_trial(&mut leader, &timeout).unwrap_err().code,
            "trial_unknown"
        );
        assert!(!trial_group_settled(group).unwrap());
        std::fs::write(&release, []).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let check = || {
            if Instant::now() < deadline {
                Ok(())
            } else {
                timeout()
            }
        };
        assert!(wait_for_trial(&mut leader, &check).is_ok());
        assert!(trial_group_settled(group).unwrap());
        std::fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn staged_entrypoint_cannot_cross_the_release_root_mount() {
        let root = Dir::open(Path::new("/"), false).unwrap();
        let proc = root.child("proc").unwrap();
        assert!(open_entrypoint(&proc, "version").is_ok());
        assert!(open_entrypoint(&root, "proc/version").is_err());
    }

    #[test]
    fn execution_preparation_preserves_replacement_directories() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let fixture = Dir::open(&parent, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        for name in [".prepare", "inputs"] {
            let job = fixture
                .mkdir(if name == "inputs" {
                    "inputs"
                } else {
                    "staging"
                })
                .unwrap();
            let replacement = job.mkdir("replacement").unwrap();
            replacement
                .write_new("untouched", b"sentinel", PRIVATE)
                .unwrap();
            let result = prepare_execution(&job, &json!({}), |_| {
                let parent = if name == "inputs" {
                    job.child(".prepare")?
                } else {
                    job.child(".")?
                };
                parent.rename(name, &parent, "displaced")?;
                job.rename("replacement", &parent, name)?;
                Ok(())
            });
            assert!(result.is_err());
            assert!(job.stat("execution").unwrap().is_none());
            assert_eq!(replacement.names().unwrap(), ["untouched"]);
            assert_eq!(replacement.read("untouched", 8).unwrap(), b"sentinel");
        }
        std::fs::remove_dir_all(&fixture.path).unwrap();
    }

    #[test]
    fn execution_preparation_cleans_stale_input_entries_for_retry() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let fixture = Dir::open(&parent, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let target = fixture.mkdir("target").unwrap();
        target.write_new("untouched", b"sentinel", PRIVATE).unwrap();
        for name in ["file", "symlink"] {
            let job = fixture.mkdir(name).unwrap();
            let staging = job.mkdir(".prepare").unwrap();
            if name == "file" {
                staging.write_new("inputs", b"stale", PRIVATE).unwrap();
            } else {
                std::os::unix::fs::symlink(&target.path, staging.path.join("inputs")).unwrap();
            }
            let failed = prepare_execution(&job, &json!({}), |_| -> Result<()> {
                panic!("a stale entry must fail before filling inputs")
            });
            assert!(failed.is_err());
            assert!(job.stat(".prepare").unwrap().is_none());
            prepare_execution(&job, &json!({}), |_| Ok(())).unwrap();
            assert!(job.stat("execution").unwrap().is_some());
        }
        assert_eq!(target.read("untouched", 8).unwrap(), b"sentinel");
        std::fs::remove_dir_all(&fixture.path).unwrap();
    }

    #[test]
    fn preparation_preserves_an_execution_directory_created_during_fill() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let mut destination = None;
        let result = prepare_execution(&job, &json!({}), |_| {
            destination = Some(job.mkdir("execution")?);
            Ok(())
        });
        assert!(result.is_err());
        let visible = job.child("execution").unwrap();
        assert!(destination.unwrap().same_directory(&visible).unwrap());
        assert!(visible.names().unwrap().is_empty());
        assert!(job.stat(".prepare").unwrap().is_none());
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn shared_launch_refuses_replaced_execution_directories() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let project = home.mkdir("project").unwrap();
        let releases = home.mkdir("releases").unwrap();
        let manifest = include_bytes!("../../../spec/examples/hello-world/author/publication.json");
        project
            .write_new("publication.json", manifest, PRIVATE)
            .unwrap();
        project
            .write_new(
                "run",
                b"#!/bin/sh\nprintf unsafe > \"$2/hello.txt\"\n",
                PRIVATE | Mode::XUSR,
            )
            .unwrap();
        let release = publication::stage(&project, &releases).unwrap();
        let job = home.mkdir("job").unwrap();
        prepare_execution(&job, &json!({}), |_| Ok(())).unwrap();
        let tree = job.child("execution").unwrap();
        let outside = home.mkdir("outside").unwrap();
        for name in ["inputs", "outputs", "work"] {
            let mut program = local_program(&release, &job, &tree, &local::unique()).unwrap();
            assert_eq!(
                program.inputs.path.as_os_str(),
                tree.path.join("inputs").as_os_str()
            );
            assert_eq!(
                program.outputs.path.as_os_str(),
                tree.path.join("outputs").as_os_str()
            );
            tree.rename(name, &tree, "original").unwrap();
            std::os::unix::fs::symlink(&outside.path, tree.path.join(name)).unwrap();
            assert!(local_program(&release, &job, &tree, &local::unique()).is_err());
            assert!(program.spawn().is_err());
            tree.remove_file(name).unwrap();
            tree.rename("original", &tree, name).unwrap();
        }
        let mut moved_root = local_program(&release, &job, &tree, &local::unique()).unwrap();
        home.rename("job", &home, "original-job").unwrap();
        let other_job = home.mkdir("job").unwrap();
        prepare_execution(&other_job, &json!({}), |_| Ok(())).unwrap();
        assert!(moved_root.spawn().is_err());
        std::fs::remove_dir_all(&other_job.path).unwrap();
        home.rename("original-job", &home, "job").unwrap();

        let mut moved_release = local_program(&release, &job, &tree, &local::unique()).unwrap();
        releases
            .rename(&release.digest, &releases, "original-release")
            .unwrap();
        let other_release = releases.mkdir(&release.digest).unwrap();
        let script = b"#!/bin/sh\nprintf unsafe > \"$2/hello.txt\"\n";
        other_release
            .write_new("run", script, PRIVATE | Mode::XUSR)
            .unwrap();
        assert!(moved_release.spawn().is_err());
        std::fs::remove_dir_all(&other_release.path).unwrap();
        releases
            .rename("original-release", &releases, &release.digest)
            .unwrap();

        let mut swapped_entrypoint =
            local_program(&release, &job, &tree, &local::unique()).unwrap();
        release
            .dir
            .write_new("replacement", script, PRIVATE | Mode::XUSR)
            .unwrap();
        release
            .dir
            .rename("replacement", &release.dir, "run")
            .unwrap();
        assert!(swapped_entrypoint.spawn().is_err());
        let substituted = b"#!/bin/sh\nprintf forged > \"$2/hello.txt\"\n";
        assert_eq!(script.len(), substituted.len());
        assert_ne!(script, substituted);
        // Keep the already verified Release, but substitute same-sized
        // bytes before building the shared trial/assignment launch command.
        release
            .dir
            .write_new("replacement", substituted, PRIVATE | Mode::XUSR)
            .unwrap();
        release
            .dir
            .rename("replacement", &release.dir, "run")
            .unwrap();
        let error = local_program(&release, &job, &tree, &local::unique())
            .err()
            .expect("staged replacement cannot supply a new baseline");
        assert_eq!(
            error.message,
            "The staged entrypoint no longer matches the pinned release"
        );
        assert!(tree.child("outputs").unwrap().names().unwrap().is_empty());
        assert!(outside.names().unwrap().is_empty());
        std::fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn smoke_budget_includes_the_byte_comparison() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let home = parent.mkdir(&local::unique()).unwrap();
        let project = home.mkdir("project").unwrap();
        let releases = home.mkdir("releases").unwrap();
        let mut manifest = local::decode(include_bytes!(
            "../../../spec/examples/hello-world/author/publication.json"
        ))
        .unwrap();
        manifest["smoke_test"] = json!("examples/smoke");
        project.write_json("publication.json", &manifest).unwrap();
        project
            .write_new("run", b"#!/bin/sh\n", PRIVATE | Mode::XUSR)
            .unwrap();
        let fixture = project.mkdir("examples").unwrap().mkdir("smoke").unwrap();
        fixture.mkdir("inputs").unwrap();
        let expected = fixture.mkdir("expected").unwrap();
        let bytes = b"Hello, world!\n";
        expected.write_new("hello.txt", bytes, PRIVATE).unwrap();
        let actual = home.mkdir("actual").unwrap();
        actual.write_new("hello.txt", bytes, PRIVATE).unwrap();

        let original = publication::stage(&project, &releases).unwrap();
        manifest["smoke_test_timeout_seconds"] = json!(300);
        project.write_json("publication.json", &manifest).unwrap();
        let override_release = publication::stage(&project, &releases).unwrap();
        assert_ne!(original.digest, override_release.digest);

        for (release, budget) in [(&original, 120), (&override_release, 300)] {
            let tested = publication::smoke_fixture(&release.dir, &release.manifest)
                .unwrap()
                .unwrap();
            assert_eq!(tested.budget, Duration::from_secs(budget));
            let clock = TrialClock::new(tested.budget);
            let elapsed = Duration::from_secs(240);
            let calls = std::cell::Cell::new(0);
            let controlled = || {
                let step = calls.get();
                calls.set(step + 1);
                let elapsed = if step < 2 { Duration::ZERO } else { elapsed };
                clock.check_at(clock.started + elapsed, clock.started_at + elapsed)
            };
            let result = compare_smoke_outputs(
                &tested.expected,
                &actual,
                &release.manifest["outputs"],
                &controlled,
            );
            assert_eq!(calls.get(), 3);
            if budget == 120 {
                assert_eq!(result.unwrap_err().code, "smoke_test_timeout");
                assert!(
                    clock
                        .check_at(
                            clock.started + Duration::from_secs(119),
                            clock.deadline - Duration::from_secs(1)
                        )
                        .is_ok()
                );
                assert_eq!(
                    clock
                        .check_at(clock.started + Duration::from_secs(120), clock.deadline)
                        .unwrap_err()
                        .code,
                    "smoke_test_timeout"
                );
            } else {
                assert!(result.is_ok());
            }
        }

        let error = |actual: &Dir| {
            compare_smoke_outputs(&expected, actual, &manifest["outputs"], &|| Ok(())).unwrap_err()
        };
        actual.write_new("extra.txt", b"extra", PRIVATE).unwrap();
        assert_eq!(error(&actual).details["path"], "extra.txt");
        actual.remove_file("extra.txt").unwrap();
        actual.remove_file("hello.txt").unwrap();
        actual
            .write_new("hello.txt", b"Hello, world!\r\n", PRIVATE)
            .unwrap();
        assert_eq!(error(&actual).details["path"], "hello.txt");
        std::fs::remove_dir_all(&home.path).unwrap();
    }

    #[test]
    fn active_release_requires_the_original_registration() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let home = parent.mkdir(&local::unique()).unwrap();
        let project = home.mkdir("project").unwrap();
        let releases = home.mkdir("releases").unwrap();
        let mut manifest = local::decode(include_bytes!(
            "../../../spec/examples/hello-world/author/publication.json"
        ))
        .unwrap();
        manifest["name"] = json!("First\tSecond");
        manifest["outputs"]["hello.txt"]["label"] = json!("One\nTwo");
        project.write_json("publication.json", &manifest).unwrap();
        let executable = Mode::RUSR | Mode::WUSR | Mode::XUSR;
        project
            .write_new("run", b"#!/bin/sh\nprintf first", executable)
            .unwrap();
        let original = publication::stage(&project, &releases).unwrap();
        project.remove_file("run").unwrap();
        project
            .write_new("run", b"#!/bin/sh\nprintf alternate", executable)
            .unwrap();
        let alternate = publication::stage(&project, &releases).unwrap();
        alternate.revalidate().unwrap();
        assert_ne!(original.digest, alternate.digest);
        assert_eq!(original.name().unwrap(), "First\tSecond");

        let candidate = original.candidate();
        let key = saved_key(&home, "registration.json", &candidate).unwrap();
        let version = local::unique();
        save_release(&home, &version, &alternate.digest).unwrap();
        assert!(staged_registration(&home, &releases, &version).is_err());
        assert_eq!(
            home.json("registration.json").unwrap()["idempotency_key"],
            key
        );

        save_release(&home, &version, &original.digest).unwrap();
        let (resumed, resumed_key) = staged_registration(&home, &releases, &version).unwrap();
        assert_eq!(resumed.digest, original.digest);
        assert_eq!(resumed_key, key);
        home.remove_file("active.json").unwrap();
        let (legacy, legacy_key) = staged_registration(&home, &releases, &version).unwrap();
        assert_eq!(legacy.digest, original.digest);
        assert_eq!(legacy_key, key);
        std::fs::remove_dir_all(home.path).unwrap();
    }

    #[test]
    fn upload_source_keeps_frozen_bytes_when_author_output_is_replaced() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let test_dir = parent.mkdir(&local::unique()).unwrap();
        let outputs = test_dir.mkdir("outputs").unwrap();
        let uploads = test_dir.mkdir("uploads").unwrap();
        outputs
            .write_new("result", b"verified bytes", PRIVATE)
            .unwrap();
        let roots = ["result".to_owned()];
        let initial = SnapshotPlan::inspect(&outputs, &roots).unwrap();
        let entries = initial.freeze(&outputs, &uploads, &roots).unwrap();
        outputs.remove_file("result").unwrap();
        outputs
            .write_new("result", b"replacement", PRIVATE)
            .unwrap();
        let bytes = uploads.read("result", 100).unwrap();
        assert_eq!(entries[0]["size"], 14);
        assert_eq!(bytes, b"verified bytes");
        assert_eq!(entries[0]["sha256"], hash(&bytes));
        std::fs::remove_dir_all(test_dir.path).unwrap();
    }

    #[test]
    fn log_reopen_rejects_symbolic_link() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let test_dir = parent.mkdir(&local::unique()).unwrap();
        std::os::unix::fs::symlink("target", test_dir.path.join("stdout")).unwrap();
        assert!(test_dir.append_file("stdout").is_err());
        assert!(test_dir.stat("target").unwrap().is_none());
        std::fs::remove_dir_all(test_dir.path).unwrap();
    }

    #[test]
    fn unsettled_local_journals_keep_their_pinned_release() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&parent, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let runs = home.mkdir("runs").unwrap();
        let run = local::unique();
        let version = local::unique();
        let job = runs.mkdir(&run).unwrap();
        job.write_json("assignment.json", &json!({"run":{"version_id": version}}))
            .unwrap();
        assert_eq!(
            local_unsettled_versions(&runs)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            vec![version]
        );
        job.write_json("delivered.json", &json!({"run_id": run}))
            .unwrap();
        assert!(local_unsettled_versions(&runs).unwrap().is_empty());
        std::fs::remove_dir_all(home.path).unwrap();
    }

    #[test]
    fn release_cleanup_resumes_detached_trees() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let home = Dir::open(&parent, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let cleanup = home.ensure("release-cleanup").unwrap();
        let name = local::unique();
        let detached = cleanup.mkdir(&name).unwrap();
        detached
            .write_new("private-file", b"detached bytes", PRIVATE)
            .unwrap();
        cleanup_release_copies(&home).unwrap();
        assert!(cleanup.stat(&name).unwrap().is_none());
        cleanup_release_copies(&home).unwrap();
        std::fs::remove_dir_all(home.path).unwrap();
    }
}
