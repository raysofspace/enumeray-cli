use crate::access;
use crate::local::{self, Dir, canonical, hash, required_id, required_number, required_string};
use crate::net::{self, Session};
use crate::publication::{self, Program, Release};
use crate::submission::copy_hashed;
use crate::worker_session::{Validity, Worker};
use crate::{Error, Output, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Method;
use rustix::fs::{Mode, Stat, fstat};
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const SUPERVISOR: &str = "enumeray-local-supervisor";
const PART_SIZE: usize = 16 * 1024 * 1024;
const PRIVATE: Mode = Mode::from_bits_truncate(0o600);
const FILE_LIMIT: u64 = 10_000 * PART_SIZE as u64;

pub fn serve(
    session: &Session,
    project: &Dir,
    name: Option<&str>,
    invite: Option<&str>,
    output: &Output,
) -> Result<u8> {
    let project_meta = project.ensure(".enumeray")?;
    // Reject a foreign project before taking its lock or allowing session refresh.
    project_binding(session, &project_meta)?;
    let _project_lock = project_meta.lock("project.lock")?;
    let (binding, home) = prepare_binding(session, &project_meta)?;
    let _worker_lock = home.lock("worker.lock")?;
    let releases = home.ensure("releases")?;
    let runs = home.ensure("runs")?;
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
        Some(Value::String(version)) if local::uuid(version) => Some(version.as_str()),
        _ => {
            return Err(Error::local(
                "The service returned an invalid active version",
            ));
        }
    };
    let (release, version, trial_id) = if let Some(version) = active {
        let (release, trial_id) = resume_release(session, &home, &releases, share, version).map_err(|error| {
            Error::new(1, "release_unavailable", "The active staged release could not be verified. Restore the exact release before restarting.")
                .with_details(json!({"share": share, "version_id": version, "cause": error.code}))
        })?;
        (release, version.to_owned(), trial_id)
    } else {
        let (release, published) =
            pending_release(session, &home, project, &releases, share, sequence)?;
        let version = required_id(&published, "version_id")?.to_owned();
        let trial_id = published["trial_id"].as_str().map(str::to_owned);
        save_release(&home, &version, &release.digest)?;
        (release, version, trial_id)
    };
    let version = version.as_str();
    let interrupted = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&interrupted))?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&interrupted))?;
    let worker = Worker::issue(session, share, worker_id)?;
    let lease = json!({"lease_id": worker.lease, "ready": false});
    home.write_json("lease.json", &lease)?;
    worker.renew(&lease)?;
    let authority = Arc::new(AtomicBool::new(true));
    let maintenance = worker.maintain(Arc::clone(&authority));
    let result = (|| {
        let queued = recover(&worker, &runs)?;
        let trial = if let Some(id) = trial_id.as_deref() {
            if active.is_none() && !queued.is_empty() {
                return Err(Error::local(
                    "A smoke trial cannot take a slot while assigned work remains",
                ));
            }
            smoke_trial(
                &home,
                &release,
                id,
                active.is_some(),
                &worker,
                &authority,
                &interrupted,
            )?
        } else {
            Value::Null
        };
        let advertised = if active.is_none() {
            json!([])
        } else {
            json!([version])
        };
        let serving = worker.renew(
            &json!({"lease_id": worker.lease, "ready": true, "ready_versions": advertised}),
        )?;
        if serving["ready"] != true || serving["ready_versions"] != advertised {
            return Err(Error::local(
                "The service did not make the staged release claimable",
            ));
        }
        let current = if active.is_some() {
            Some(access::describe(session, share)?)
        } else {
            None
        };
        let desired_name = match name {
            Some(name) => name,
            None => release.name()?,
        };
        let mut activation_confirmed = true;
        let description = match current {
            Some(current) if name.is_none() || current["name"] == desired_name => current,
            previous => {
                let activation = json!({"expected_version_id": active, "expected_activation_seq": sequence,
                    "worker_id": worker_id, "lease_id": worker.lease, "name": desired_name, "trial": trial});
                let key = saved_key(&home, "activation.json", &activation)?;
                let result = session
                    .request(
                        Method::POST,
                        &format!("{share_path}/versions/{version}/activate"),
                    )
                    .key(&key)
                    .value(&activation)?
                    .json(&[200]);
                match (result, previous) {
                    (Ok(description), _) => description,
                    (Err(error), Some(_)) if worker.validity().is_ok() => {
                        let current = access::describe(session, share)?;
                        if current["name"] != activation["name"] {
                            activation_confirmed = false;
                            report_candidate_error(output, error, share)?;
                        }
                        current
                    }
                    (Err(error), _) => return Err(error),
                }
            }
        };
        if description["version_id"] != version
            || description["share"] != share
            || description["online"] != true
        {
            return Err(Error::local(
                "The expected release did not become available",
            ));
        }
        let name = required_string(&description, "name")?;
        publication::label(name)?;
        output.emit(
            "ready",
            json!({"share": share, "version_id": version, "name": name, "online": true,
            "max_queued": serving["max_queued"], "max_input_bytes": serving["max_input_bytes"],
            "max_output_bytes": serving["max_output_bytes"]}),
        )?;
        if activation_confirmed && let Some(email) = invite {
            let handoff = access::invite(session, project, share, email)
                .and_then(|invited| output.emit("invited", invited));
            if let Err(error) = handoff {
                access::report_invitation_failure(output, error, share);
            }
        }
        let context = ExecutionContext {
            worker: &worker,
            runs: &runs,
            release: &release,
            share,
            version,
            interrupted: &interrupted,
            authority: &authority,
        };
        for assignment in queued {
            context.execute(assignment)?;
        }
        while !interrupted.load(Ordering::Acquire) && authority.load(Ordering::Acquire) {
            worker.validity()?;
            if let Some(assignment) = claim(&worker, &home, share, version)? {
                context.execute(assignment)?;
            } else {
                thread::sleep(Duration::from_millis(200));
            }
        }
        if !authority.load(Ordering::Acquire) {
            return Err(Error::local("The live worker lease could not be renewed"));
        }
        Ok(())
    })();
    maintenance.stop();
    let released = worker
        .request(Method::DELETE, "/worker/lease")
        .and_then(|request| request.timeout(Duration::from_secs(5)).send(&[204]));
    result?;
    released?;
    output.emit(
        "interrupted",
        json!({"code": "interrupted", "message": "Sharing stopped", "retryable": false}),
    )?;
    Ok(130)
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

fn pending_release(
    session: &Session,
    home: &Dir,
    project: &Dir,
    releases: &Dir,
    share: &str,
    sequence: u64,
) -> Result<(Release, Value)> {
    let expected = json!({"expected_version_id": null, "expected_activation_seq": sequence});
    if home.stat("publication-attempt.json")?.is_none() {
        home.write_json("publication-attempt.json", &expected)?;
    }
    if home.json("publication-attempt.json")? != expected {
        return Err(Error::local(
            "The pending publication's activation expectations changed",
        ));
    }
    if home.stat("registration.json")?.is_some() {
        let registration = home.json("registration.json")?;
        let candidate = &registration["request"];
        let key = required_id(&registration, "idempotency_key")?;
        let published = confirm_registration(session, share, candidate, key)?;
        let retry = published["trial_id"]
            .as_str()
            .map(|trial| -> Result<_> {
                let trials = home.ensure("trials")?;
                if trials.stat(trial)?.is_none() {
                    return Ok(false);
                }
                let job = trials.child(trial)?;
                if job.stat("trial.json")?.is_none() {
                    return Ok(false);
                }
                let record = job.json("trial.json")?;
                Ok(record["trial_id"] == trial
                    && record["digest"] == candidate["digest"]
                    && matches!(
                        record["state"].as_str(),
                        Some("failed" | "timed_out" | "interrupted")
                    ))
            })
            .transpose()?
            .unwrap_or(false);
        if !retry {
            let release = Release::open(releases, required_string(candidate, "digest")?)?;
            if release.candidate() != *candidate {
                return Err(Error::local(
                    "The staged bytes differ from the pending candidate",
                ));
            }
            return Ok((release, published));
        }
    }
    let release = publication::stage(project, releases)?;
    let candidate = release.candidate();
    let key = local::unique();
    home.write_json(
        "registration.json",
        &json!({"request": candidate, "idempotency_key": key}),
    )?;
    let published = confirm_registration(session, share, &candidate, &key)?;
    Ok((release, published))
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

fn report_candidate_error(output: &Output, error: Error, share: &str) -> Result<()> {
    if output.json {
        output.emit(
            "candidate_error",
            error.with_details(json!({"share": share})).data(),
        )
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

fn recover(worker: &Worker, runs: &Dir) -> Result<Vec<Value>> {
    let mut pending = Vec::new();
    let mut ids = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut path = "/worker/assignments".to_owned();
    loop {
        let page = worker.inspect(&path)?;
        let items = page["items"]
            .as_array()
            .ok_or_else(|| Error::invalid("Invalid assignment page"))?;
        for item in items {
            let id = required_id(&item["run"], "run_id")?;
            if !ids.insert(id.to_owned()) {
                return Err(Error::invalid("Repeated assignment while reconciling"));
            }
            if let Some(path) = runs.stat(id)? {
                if rustix::fs::FileType::from_raw_mode(path.st_mode)
                    != rustix::fs::FileType::Directory
                {
                    return Err(Error::local("Unsafe worker run state"));
                }
                let journal = runs.child(id)?.json("assignment.json")?;
                if journal["assignment_id"] != item["assignment_id"]
                    || journal["digest"] != item["digest"]
                {
                    return Err(Error::local(
                        "The recovered assignment differs from the local journal",
                    ));
                }
            } else {
                return Err(Error::local(
                    "The recovered assignment has no independent local launch evidence",
                ));
            }
            pending.push(item.clone());
        }
        if page["next_cursor"].is_null() {
            break;
        }
        let cursor = required_string(&page, "next_cursor")?;
        if !seen.insert(cursor.to_owned()) {
            return Err(Error::invalid("Repeated assignment page cursor"));
        }
        path = net::with_cursor("/worker/assignments", cursor)?;
    }
    for id in runs.names()? {
        if !local::uuid(&id) {
            return Err(Error::local("Invalid worker run journal directory"));
        }
        if !ids.contains(&id) {
            let directory = runs.child(&id)?;
            let journal = directory.json("assignment.json")?;
            if directory.stat("delivered.json")?.is_some() {
                continue;
            }
            let assignment = worker.inspect(&format!("/worker/assignments/{id}"))?;
            if assignment["assignment_id"] != journal["assignment_id"] {
                return Err(Error::local("The journaled assignment did not reconcile"));
            }
            if assignment["run"]["recovery"]["closed_at"].is_null() {
                pending.push(assignment);
            }
        }
    }
    Ok(pending)
}

fn claim(worker: &Worker, home: &Dir, share: &str, version: &str) -> Result<Option<Value>> {
    let body = json!({"lease_id": worker.lease});
    let key = saved_key(home, "claim.json", &body)?;
    let assignment = worker
        .request(Method::POST, "/worker/claim")?
        .key(&key)
        .json(&[200, 204]);
    let assignment = match assignment {
        Err(error) if error.retryable() => return Ok(None),
        result => result?,
    };
    if assignment.is_null() {
        home.remove_file("claim.json")?;
        home.sync()?;
        return Ok(None);
    }
    if assignment["run"]["share"] != share || assignment["run"]["version_id"] != version {
        return Err(Error::local(
            "The assignment does not match the live release",
        ));
    }
    Ok(Some(assignment))
}

struct ExecutionContext<'a> {
    worker: &'a Worker,
    runs: &'a Dir,
    release: &'a Release,
    share: &'a str,
    version: &'a str,
    interrupted: &'a AtomicBool,
    authority: &'a AtomicBool,
}

impl ExecutionContext<'_> {
    fn execute(&self, original: Value) -> Result<()> {
        let run_id = required_id(&original["run"], "run_id")?.to_owned();
        let assignment_id = required_id(&original, "assignment_id")?.to_owned();
        if original["digest"] != self.release.digest
            || original["run"]["version_id"] != self.version
            || original["run"]["share"] != self.share
            || original["submission"]["share"] != self.share
            || original["submission"]["version_id"] != self.version
        {
            return Err(Error::local(
                "Assignment does not match the pinned executable and input contract",
            ));
        }
        let job = self.runs.ensure(&run_id)?;
        let _lock = job.lock("assignment.lock")?;
        if job.stat("assignment.json")?.is_none() {
            job.write_json("assignment.json", &original)?;
        } else {
            let existing = job.json("assignment.json")?;
            if existing["assignment_id"] != assignment_id
                || existing["submission"] != original["submission"]
                || existing["digest"] != original["digest"]
            {
                return Err(Error::local(
                    "The assignment differs from the durable local journal",
                ));
            }
        }
        let endpoint = format!("/worker/assignments/{run_id}");
        let mut current = original;
        let mut supervisor = None;
        if job.stat("launch.json")?.is_none() {
            if self.interrupted.load(Ordering::Acquire) {
                return Ok(());
            }
            self.release.revalidate()?;
            let submitted = &current["submission"];
            let declaration = &self.release.manifest["inputs"];
            let parameters =
                crate::parameters::effective(&declaration["parameters"], &submitted["parameters"])
                    .map_err(|_| {
                        Error::local("Assignment parameters do not match the pinned declaration")
                    })?;
            if parameters != submitted["parameters"] {
                return Err(Error::local("Assignment omitted effective parameters"));
            }
            let input = assigned_input(&declaration["files"], &submitted["entries"])?;
            prepare_execution(&job, &parameters, |inputs| {
                if let Some(input) = &input {
                    let response = self
                        .worker
                        .request(Method::GET, &format!("/blobs/{}", input.blob))?
                        .send(&[200])?;
                    let headers = response.headers();
                    if response.content_length() != Some(input.size)
                        || headers
                            .get("x-blob-sha256")
                            .and_then(|value| value.to_str().ok())
                            != Some(input.digest)
                        || headers
                            .get("content-type")
                            .and_then(|value| value.to_str().ok())
                            != Some("application/octet-stream")
                    {
                        return Err(Error::corruption());
                    }
                    let mut frozen = inputs.create_file(input.path, Mode::RUSR)?;
                    let (size, digest) = copy_hashed(response.take(input.size + 1), &mut frozen)?;
                    if size != input.size || digest != input.digest {
                        return Err(Error::corruption());
                    }
                    frozen.sync_all()?;
                    inputs.sync()?;
                }
                Ok(())
            })?;
            let mut intent = json!({"schema_version": 1, "run_id": run_id, "assignment_id": assignment_id,
                "digest": self.release.digest, "entrypoint": self.release.entrypoint, "state": "intent"});
            job.write_json("launch.json", &intent)?;
            let checked = self.worker.validity()?;
            current = self.worker.inspect(&endpoint)?;
            if current["assignment_id"] != assignment_id
                || current["run"]["run_id"] != run_id
                || current["digest"] != self.release.digest
                || current["submission"] != job.json("assignment.json")?["submission"]
            {
                return Err(Error::local("The assignment changed before launch"));
            }
            if !self.authority.load(Ordering::Acquire) || self.interrupted.load(Ordering::Acquire) {
                return Ok(());
            }
            let validity = checked.earliest(self.worker.validity()?);
            validity.check()?;
            if current["run"]["cancellation"] == "requested" {
                intent["state"] = json!("cancelled");
                intent["started_at"] = Value::Null;
                intent["finished_at"] = json!(local::now()?);
                job.write_json("launch.json", &intent)?;
            } else {
                if current["run"]["state"] != "queued" {
                    return Err(Error::local(
                        "The assignment is no longer queued for its first launch",
                    ));
                }
                let executable = std::env::current_exe()?;
                let mut launch = Command::new(executable);
                launch
                    .arg0(SUPERVISOR)
                    .args([job.path.as_os_str(), self.release.dir.path.as_os_str()])
                    .args(validity.local_arguments())
                    .process_group(0)
                    .env_clear()
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                validity.check()?;
                match launch.spawn() {
                    Ok(process) => supervisor = Some(process),
                    Err(_) => {
                        intent["state"] = json!("failed");
                        intent["started_at"] = Value::Null;
                        intent["finished_at"] = json!(local::now()?);
                        job.write_json("launch.json", &intent)?;
                    }
                }
            }
        }
        let evidence = loop {
            if !self.authority.load(Ordering::Acquire) || self.interrupted.load(Ordering::Acquire) {
                return Ok(());
            }
            self.worker.validity()?;
            let snapshot = job.json("launch.json")?;
            if snapshot["assignment_id"] != assignment_id
                || snapshot["run_id"] != run_id
                || snapshot["digest"] != self.release.digest
            {
                return Err(Error::local(
                    "The launch journal does not match the assignment",
                ));
            }
            let state = required_string(&snapshot, "state")?;
            if snapshot["started_at"].is_string() && current["run"]["state"] == "queued" {
                current = report(
                    self.worker,
                    &endpoint,
                    &current,
                    "running",
                    &snapshot["started_at"],
                    &Value::Null,
                )?;
            }
            if matches!(state, "succeeded" | "failed" | "cancelled") {
                break snapshot;
            }
            if let Some(child) = supervisor.as_mut() {
                if child.try_wait()?.is_some() {
                    let final_snapshot = job.json("launch.json")?;
                    if matches!(
                        final_snapshot["state"].as_str(),
                        Some("succeeded" | "failed" | "cancelled")
                    ) {
                        continue;
                    }
                    return Err(Error::local(
                        "The local supervisor stopped without a durable outcome",
                    ));
                }
            } else {
                return Err(Error::local(
                    "The prior launch has no proven terminal outcome",
                ));
            }
            thread::sleep(Duration::from_millis(30));
        };
        if let Some(mut supervisor) = supervisor {
            let _ = supervisor.wait();
        }
        if !matches!(
            current["run"]["state"].as_str(),
            Some("succeeded" | "failed" | "cancelled")
        ) {
            current = report(
                self.worker,
                &endpoint,
                &current,
                required_string(&evidence, "state")?,
                &evidence["started_at"],
                &evidence["finished_at"],
            )?;
        }
        let execution = job.child("execution")?;
        if current["run"]["logs_closed"] != true {
            publish_logs(self.worker, &endpoint, &current, &execution.child("logs")?)?;
        }
        let result = publish_outputs(
            self.worker,
            self.release,
            &job,
            &execution.child("outputs")?,
            &current,
        )?;
        let finalized = self
            .worker
            .request(Method::PUT, &format!("{endpoint}/result"))?
            .value(&result)?
            .json(&[200])?;
        if finalized != result {
            return Err(Error::local(
                "The finalized file inventory differs from the verified output",
            ));
        }
        job.write_json(
            "delivered.json",
            &json!({"run_id": run_id, "assignment_id": assignment_id}),
        )?;
        let home = Dir::open(
            self.runs
                .path
                .parent()
                .ok_or_else(|| Error::local("Missing worker state"))?,
            false,
        )?;
        if home.stat("claim.json")?.is_some() {
            home.remove_file("claim.json")?;
            home.sync()?;
        }
        Ok(())
    }
}

struct AssignedInput<'a> {
    path: &'a str,
    blob: &'a str,
    size: u64,
    digest: &'a str,
}

fn assigned_input<'a>(slots: &Value, entries: &'a Value) -> Result<Option<AssignedInput<'a>>> {
    let entries = entries
        .as_array()
        .ok_or_else(|| Error::local("Invalid assignment input inventory"))?;
    let Some(entry) = entries.first() else {
        let required = slots
            .as_object()
            .is_some_and(|slots| slots.values().any(|slot| slot["required"] != false));
        return if required {
            Err(Error::local("Assignment omitted a required input"))
        } else {
            Ok(None)
        };
    };
    let path = required_string(entry, "path")?;
    let digest = required_string(entry, "sha256")?;
    let size = required_number(entry, "size")?;
    if entries.len() != 1
        || entry["kind"] != "file"
        || !slots
            .as_object()
            .is_some_and(|slots| slots.contains_key(path))
        || path.contains('/')
        || size > FILE_LIMIT
        || digest.len() != 64
        || !local::lower_hex(digest)
        || !entry.as_object().is_some_and(|entry| entry.len() == 5)
    {
        return Err(Error::local(
            "Assignment input does not match the pinned declaration",
        ));
    }
    local::portable(path)?;
    Ok(Some(AssignedInput {
        path,
        blob: required_id(entry, "blob_id")?,
        size,
        digest,
    }))
}

fn prepare_execution(
    job: &Dir,
    parameters: &Value,
    fill: impl FnOnce(&Dir) -> Result<()>,
) -> Result<()> {
    if job.stat("execution")?.is_some() {
        return Err(Error::local(
            "Execution directory already exists without a launch record",
        ));
    }
    let staging = job.mkdir(".prepare")?;
    let result = (|| {
        let inputs = staging.mkdir("inputs")?;
        inputs.write_new("parameters.json", &canonical(parameters)?, Mode::RUSR)?;
        fill(&inputs)?;
        staging.mkdir("outputs")?;
        staging.mkdir("work")?;
        let logs = staging.mkdir("logs")?;
        logs.write_new("stdout", b"", PRIVATE)?;
        logs.write_new("stderr", b"", PRIVATE)?;
        staging.mkdir("state")?;
        job.rename(".prepare", job, "execution")
    })();
    if result.is_err() && job.stat(".prepare")?.is_some() {
        std::fs::remove_dir_all(&staging.path)?;
        job.sync()?;
    }
    result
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
        if !same_directory(&job, self.job)?
            || !same_directory(&release, &self.release.dir)?
            || !local::same_file(
                &self.entry_identity,
                &entrypoint_identity(&open_entrypoint(&release, &self.release.entrypoint)?)?,
            )
            || !self.tree.is_bound_to(&job, "execution")?
            || !self.inputs.is_bound_to(self.tree, "inputs")?
            || !self.outputs.is_bound_to(self.tree, "outputs")?
            || !self.work.is_bound_to(self.tree, "work")?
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
    if let Some((parent, name)) = entrypoint.rsplit_once('/') {
        let mut components = parent.split('/');
        let mut dir = root.child(components.next().unwrap_or_default())?;
        for component in components {
            dir = dir.child(component)?;
        }
        dir.file(name)
    } else {
        root.file(entrypoint)
    }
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
    let inputs = tree.child("inputs")?;
    let outputs = tree.child("outputs")?;
    let work = tree.child("work")?;
    let logs = tree.child("logs")?;
    let stdout = logs.append_file("stdout")?;
    let stderr = logs.append_file("stderr")?;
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
        .stdout(stdout)
        .stderr(stderr)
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

fn smoke_trial(
    home: &Dir,
    release: &Release,
    id: &str,
    already_active: bool,
    worker: &Worker,
    authority: &AtomicBool,
    interrupted: &AtomicBool,
) -> Result<Value> {
    let attestation = json!({"trial_id": id, "digest": release.digest, "outcome": "passed"});
    let job = home.ensure("trials")?.ensure(id)?;
    let _lock = job.lock("trial.lock")?;
    if saved_trial_pass(&job, id, &release.digest)? {
        return Ok(attestation);
    }
    if already_active {
        return Err(Error::local(
            "The published staged release has no local passing smoke trial",
        ));
    }
    release.revalidate()?;
    let fixture = publication::smoke_fixture(&release.dir, &release.manifest)?
        .ok_or_else(|| Error::local("A trial registration omitted its staged fixture"))?;
    prepare_execution(&job, &fixture.parameters, |inputs| {
        for name in fixture.inputs.names()? {
            if name == "parameters.json" {
                continue;
            }
            let source = fixture.inputs.file(&name)?;
            let original = fixture
                .inputs
                .stat(&name)?
                .ok_or_else(|| Error::local("A staged fixture file disappeared"))?;
            let limit = u64::try_from(original.st_size)
                .ok()
                .filter(|size| *size <= FILE_LIMIT)
                .ok_or_else(|| {
                    Error::invalid("A staged fixture file exceeds the supported size")
                })?;
            let mut destination = inputs.create_file(&name, Mode::RUSR)?;
            let evidence = copy_hashed(source.take(limit + 1), &mut destination)?;
            destination.sync_all()?;
            if evidence.0 != limit
                || copy_hashed(inputs.file(&name)?, std::io::sink())? != evidence
                || !fixture
                    .inputs
                    .stat(&name)?
                    .is_some_and(|after| local::same_file(&original, &after))
            {
                return Err(Error::local("Staged smoke input changed during copying"));
            }
        }
        inputs.sync()
    })?;
    let tree = job.child("execution")?;
    let mut launch = local_program(release, &job, &tree, id)?;
    worker.validity()?.check()?;
    if interrupted.load(Ordering::Acquire) {
        return Err(Error::new(
            130,
            "interrupted",
            "Sharing was interrupted before the staged smoke trial",
        ));
    }
    let clock = TrialClock::new(fixture.budget);
    let started_at = clock
        .started_at
        .format(&Rfc3339)
        .map_err(|_| Error::local("Invalid smoke start time"))?;
    let deadline = clock
        .deadline
        .format(&Rfc3339)
        .map_err(|_| Error::local("Invalid smoke deadline"))?;
    let mut record = json!({"schema_version": 1, "trial_id": id, "digest": release.digest,
        "workspace": tree.path, "started_at": started_at, "deadline": deadline, "state": "intent"});
    job.write_json("trial.json", &record)?;
    let check = || {
        clock.check()?;
        if interrupted.load(Ordering::Acquire) {
            return Err(Error::new(
                130,
                "interrupted",
                "Sharing was interrupted during the staged smoke trial",
            ));
        }
        if !authority.load(Ordering::Acquire) {
            return Err(Error::local(
                "The worker lost authority during the staged smoke trial",
            ));
        }
        worker.validity()?.check()
    };
    let result = (|| {
        check()?;
        let mut child = launch.spawn()?;
        wait_for_trial(&mut child, &check)?;
        let logs = tree.child("logs")?;
        logs.file("stdout")?.sync_all()?;
        logs.file("stderr")?.sync_all()?;
        let outputs = tree.child("outputs")?;
        compare_smoke_outputs(
            &fixture.expected,
            &outputs,
            &release.manifest["outputs"],
            &check,
        )?;
        release.revalidate()?;
        let finished_at = OffsetDateTime::now_utc();
        check()?;
        persist_trial_pass(&job, &mut record, finished_at, || {
            // Certify only an already durable positive proof.
            let confirmed_at = OffsetDateTime::now_utc();
            clock.check_at(Instant::now(), confirmed_at)?;
            check()?;
            Ok(confirmed_at)
        })
    })();
    if let Err(error) = &result {
        let state = match error.code.as_str() {
            "smoke_test_timeout" => "timed_out",
            "interrupted" => "interrupted",
            "trial_unknown" => "unknown",
            _ => "failed",
        };
        record["state"] = json!(state);
        record["finished_at"] = json!(local::now()?);
        job.write_json("trial.json", &record)?;
    }
    result?;
    if !saved_trial_pass(&job, id, &release.digest)? {
        return Err(Error::new(
            1,
            "trial_unknown",
            "The finished smoke trial proof is missing",
        ));
    }
    Ok(attestation)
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
    match test_kill_process_group(group) {
        Ok(()) | Err(rustix::io::Errno::PERM) => Ok(false),
        Err(rustix::io::Errno::SRCH) => Ok(true),
        Err(_) => Err(unknown_trial()),
    }
}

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
    let expected_names = publication::file_tree(expected, slots, false)?;
    let actual_names = actual.names()?;
    if let Some(path) = expected_names
        .iter()
        .find(|name| !actual_names.contains(name))
        .or_else(|| {
            actual_names
                .iter()
                .find(|name| !expected_names.contains(name))
        })
    {
        return Err(smoke_mismatch(path));
    }
    publication::file_tree(actual, slots, false)?;
    let mut reference = [0; 65536];
    let mut computed = [0; 65536];
    for name in expected_names {
        let mut wanted = expected.file(&name)?;
        let mut made = actual.file(&name)?;
        let size = wanted.metadata()?.len();
        if made.metadata()?.len() != size {
            return Err(smoke_mismatch(&name));
        }
        let mut remaining = size;
        while remaining != 0 {
            check()?;
            let chunk = remaining.min(reference.len() as u64) as usize;
            wanted.read_exact(&mut reference[..chunk])?;
            made.read_exact(&mut computed[..chunk])?;
            if reference[..chunk] != computed[..chunk] {
                return Err(smoke_mismatch(&name));
            }
            remaining -= chunk as u64;
        }
        if wanted.read(&mut reference[..1])? != 0 || made.read(&mut computed[..1])? != 0 {
            return Err(smoke_mismatch(&name));
        }
    }
    check()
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
    let _singleton = job.lock("supervisor.lock")?;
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
    let tree = job.child("execution")?;
    let logs = tree.child("logs")?;
    let mut launch = local_program(&release, &job, &tree, &id)?;
    journal["state"] = json!("spawning");
    journal["supervisor_pid"] = json!(process::id());
    job.write_json("launch.json", &journal)?;
    let began = local::now()?;
    validity.check()?;
    match launch.spawn() {
        Ok(mut process) => {
            journal["state"] = json!("running");
            journal["started_at"] = json!(began);
            journal["process_id"] = json!(process.id());
            job.write_json("launch.json", &journal)?;
            journal["state"] = json!(if process.wait()?.success() {
                "succeeded"
            } else {
                "failed"
            });
        }
        Err(_) => {
            journal["state"] = json!("failed");
            journal["started_at"] = Value::Null;
        }
    }
    logs.file("stdout")?.sync_all()?;
    logs.file("stderr")?.sync_all()?;
    journal["finished_at"] = json!(local::now()?);
    job.write_json("launch.json", &journal)
}

fn report(
    worker: &Worker,
    endpoint: &str,
    observation: &Value,
    state: &str,
    start: &Value,
    finish: &Value,
) -> Result<Value> {
    let revision = required_number(observation, "revision")?
        .checked_add(1)
        .ok_or_else(|| Error::local("The execution revision is exhausted"))?;
    let body =
        json!({"revision": revision, "state": state, "started_at": start, "finished_at": finish});
    let updated = worker
        .request(Method::PUT, &format!("{endpoint}/execution"))?
        .value(&body)?
        .json(&[200])?;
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

fn publish_logs(worker: &Worker, endpoint: &str, assignment: &Value, logs: &Dir) -> Result<()> {
    let mut offset = 0u64;
    let skip = required_number(assignment, "next_offset")?;
    for stream in ["stdout", "stderr"] {
        let mut file = logs.file(stream)?;
        let mut bytes = vec![0; 65_536];
        loop {
            let size = file.read(&mut bytes)?;
            if size == 0 {
                break;
            }
            let record = json!({"offset": offset, "stream": stream, "data": STANDARD.encode(&bytes[..size])});
            offset += 1;
            if offset <= skip {
                continue;
            }
            let response = worker
                .request(Method::PUT, &format!("{endpoint}/logs"))?
                .value(&json!({"items": [record], "close": false}))?
                .json(&[200])?;
            if response["next_offset"] != offset {
                return Err(Error::local(
                    "The service did not acknowledge the log offset",
                ));
            }
        }
    }
    if skip > offset {
        return Err(Error::local("Saved logs are behind the service log offset"));
    }
    let response = worker
        .request(Method::PUT, &format!("{endpoint}/logs"))?
        .value(&json!({"items": [], "close": true}))?
        .json(&[200])?;
    if response["closed"] != true || response["next_offset"] != offset {
        return Err(Error::local("The service did not seal both log streams"));
    }
    Ok(())
}

fn publish_outputs(
    worker: &Worker,
    release: &Release,
    job: &Dir,
    outputs: &Dir,
    assignment: &Value,
) -> Result<Value> {
    let declarations = release.manifest["outputs"]
        .as_object()
        .ok_or_else(|| Error::invalid("Invalid output declarations"))?;
    let mut complete = assignment["run"]["state"] == "succeeded";
    let cap = required_number(&assignment["run"], "max_output_bytes")?;
    let mut entries = Vec::new();
    let mut total = 0u64;
    let uploads = job.ensure("uploads")?;
    for (index, (name, declaration)) in declarations.iter().enumerate() {
        let Some(stat) = outputs.stat(name)? else {
            if declaration["required"] != false {
                complete = false;
            }
            continue;
        };
        if !local::regular(&stat) || stat.st_dev != outputs.identity()?.st_dev {
            complete = false;
            continue;
        }
        let maximum = cap.saturating_sub(total).min(167_772_160_000);
        let Some((snapshot, size, sha256)) =
            snapshot_output(&uploads, outputs, name, &stat, maximum)?
        else {
            complete = false;
            continue;
        };
        let run = required_id(&assignment["run"], "run_id")?;
        let assigned = required_id(assignment, "assignment_id")?;
        let reservation = json!({"target": {"kind": "output", "run_id": run, "assignment_id": assigned}, "size": size, "sha256": sha256});
        let key = saved_key(&uploads, &format!("{index}.json"), &reservation)?;
        let blob = publish_file(
            |method, path| worker.request(method, path),
            &key,
            &reservation,
            snapshot,
        )?;
        total += size;
        entries.push(
            json!({"path": name, "kind": "file", "size": size, "sha256": sha256, "blob_id": blob}),
        );
    }
    Ok(json!({"complete": complete, "entries": entries}))
}

fn snapshot_output(
    snapshot_dir: &Dir,
    outputs: &Dir,
    name: &str,
    before: &rustix::fs::Stat,
    cap: u64,
) -> Result<Option<(File, u64, String)>> {
    let original_size =
        u64::try_from(before.st_size).map_err(|_| Error::local("Invalid output size"))?;
    if original_size > cap {
        return Ok(None);
    }
    let source = outputs.file(name)?;
    let opened = rustix::fs::fstat(&source)
        .map_err(|_| Error::local("Could not check the opened output file"))?;
    if !local::same_file(before, &opened) {
        return Ok(None);
    }
    let mut snapshot = snapshot_dir.private_scratch()?;
    let (size, sha256) = copy_hashed((&source).take(original_size + 1), &mut snapshot)?;
    let after = rustix::fs::fstat(&source)
        .map_err(|_| Error::local("Could not check the frozen output file"))?;
    if size != original_size
        || !local::same_file(before, &after)
        || !outputs
            .stat(name)?
            .is_some_and(|visible| local::same_file(before, &visible))
    {
        return Ok(None);
    }
    snapshot.rewind()?;
    Ok(Some((snapshot, size, sha256)))
}

pub fn publish_file(
    request: impl Fn(Method, &str) -> Result<net::Request>,
    key: &str,
    reservation: &Value,
    mut source: impl Read,
) -> Result<String> {
    let upload = request(Method::POST, "/uploads")?
        .key(key)
        .value(reservation)?
        .json(&[201])?;
    let upload_id = required_id(&upload, "upload_id")?;
    let blob_id = required_id(&upload, "blob_id")?;
    if upload["size"] != reservation["size"]
        || upload["sha256"] != reservation["sha256"]
        || upload["part_size"] != PART_SIZE
    {
        return Err(Error::local(
            "The service reserved a different file fingerprint",
        ));
    }
    let mut remaining = required_number(reservation, "size")?;
    let mut part = 1u32;
    while remaining > 0 {
        let size = remaining.min(PART_SIZE as u64) as usize;
        let mut bytes = vec![0; size];
        source.read_exact(&mut bytes)?;
        let digest = hash(&bytes);
        let reply = request(Method::PUT, &format!("/uploads/{upload_id}/parts/{part}"))?
            .part(bytes, &digest)
            .json(&[200])?;
        if reply["part"] != part || reply["size"] != size || reply["sha256"] != digest {
            return Err(Error::local(
                "The service did not acknowledge the exact file part",
            ));
        }
        part += 1;
        remaining -= size as u64;
    }
    let mut verified =
        request(Method::POST, &format!("/uploads/{upload_id}/complete"))?.json(&[200, 202])?;
    for _ in 0..100 {
        if verified["state"] == "verified" {
            break;
        }
        thread::sleep(Duration::from_millis(200));
        verified = request(Method::GET, &format!("/uploads/{upload_id}"))?.json(&[200])?;
    }
    if verified["state"] != "verified"
        || verified["size"] != reservation["size"]
        || verified["sha256"] != reservation["sha256"]
        || verified["upload_id"] != upload_id
        || verified["blob_id"] != blob_id
    {
        return Err(Error::local(
            "The service did not verify the exact file object",
        ));
    }
    Ok(blob_id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let initial = outputs.stat("result").unwrap().unwrap();
        let (mut frozen, size, sha256) =
            snapshot_output(&uploads, &outputs, "result", &initial, 100)
                .unwrap()
                .unwrap();
        outputs.remove_file("result").unwrap();
        outputs
            .write_new("result", b"replacement", PRIVATE)
            .unwrap();
        assert!(uploads.names().unwrap().is_empty());
        let mut bytes = Vec::new();
        frozen.read_to_end(&mut bytes).unwrap();
        assert_eq!(size, 14);
        assert_eq!(bytes, b"verified bytes");
        assert_eq!(sha256, hash(&bytes));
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
}
