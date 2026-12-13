use crate::access;
use crate::local::{
    self, Dir, canonical, empty_parameters, hash, required_id, required_number, required_string,
};
use crate::net::{self, Session};
use crate::publication::{self, Release};
use crate::submission::copy_hashed;
use crate::worker_session::{Validity, Worker};
use crate::{Error, Output, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Method;
use rustix::fs::Mode;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

pub const SUPERVISOR: &str = "enumeray-local-supervisor";
const PART_SIZE: usize = 16 * 1024 * 1024;
const PRIVATE: Mode = Mode::from_bits_truncate(0o600);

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
    let (release, version) = if let Some(version) = active {
        let release = resume_release(session, &home, &releases, share, version).map_err(|error| {
            Error::new(1, "release_unavailable", "The active staged release could not be verified. Restore the exact release before restarting.")
                .with_details(json!({"share": share, "version_id": version, "cause": error.code}))
        })?;
        (release, version.to_owned())
    } else {
        let release = publication::stage(project, &releases)?;
        let published = register_release(session, &home, share, &release.candidate())?;
        let version = required_id(&published, "version_id")?.to_owned();
        save_release(&home, &version, &release.digest)?;
        (release, version)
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
                    "worker_id": worker_id, "lease_id": worker.lease, "name": desired_name, "trial": null});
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
) -> Result<Release> {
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
    Ok(release)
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

fn register_release(
    session: &Session,
    home: &Dir,
    share: &str,
    candidate: &Value,
) -> Result<Value> {
    let key = saved_key(home, "registration.json", candidate)?;
    confirm_registration(session, share, candidate, &key)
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
    if published["share"] != share
        || published["digest"] != candidate["digest"]
        || !published["trial_id"].is_null()
    {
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
            || original["submission"]["entries"] != json!([])
            || !empty_parameters(&original["submission"]["parameters"])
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
            prepare_execution(&job, &current["submission"]["parameters"])?;
            let mut intent = json!({"schema_version": 1, "run_id": run_id, "assignment_id": assignment_id,
                "digest": self.release.digest, "entrypoint": self.release.entrypoint, "state": "intent"});
            job.write_json("launch.json", &intent)?;
            let checked = self.worker.validity()?;
            current = self.worker.inspect(&endpoint)?;
            if current["assignment_id"] != assignment_id
                || current["run"]["run_id"] != run_id
                || current["digest"] != self.release.digest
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

fn prepare_execution(job: &Dir, parameters: &Value) -> Result<()> {
    if job.stat("execution")?.is_some() {
        return Err(Error::local(
            "Execution directory already exists without a launch record",
        ));
    }
    let staging = job.mkdir(".prepare")?;
    let inputs = staging.mkdir("inputs")?;
    inputs.write_new("parameters.json", &canonical(parameters)?, Mode::RUSR)?;
    staging.mkdir("outputs")?;
    staging.mkdir("work")?;
    let logs = staging.mkdir("logs")?;
    logs.write_new("stdout", b"", PRIVATE)?;
    logs.write_new("stderr", b"", PRIVATE)?;
    staging.mkdir("state")?;
    job.rename(".prepare", job, "execution")
}

pub fn supervise(job: &Path, release: &Path, validity: Validity) -> Result<()> {
    validity.check()?;
    let job = Dir::open(job, false)?;
    let _singleton = job.lock("supervisor.lock")?;
    let root = Dir::open(release, false)?;
    let mut journal = job.json("launch.json")?;
    let id = required_id(&journal, "run_id")?.to_owned();
    let digest = required_string(&journal, "digest")?.to_owned();
    let entry = required_string(&journal, "entrypoint")?.to_owned();
    local::portable(&entry)?;
    if journal["schema_version"] != 1
        || journal["state"] != "intent"
        || job.path.file_name().and_then(|name| name.to_str()) != Some(&id)
        || root.path.file_name().and_then(|name| name.to_str()) != Some(&digest)
    {
        return Err(Error::local("No matching durable local launch intent"));
    }
    let tree = job.child("execution")?;
    let logs = tree.child("logs")?;
    let work = tree.child("work")?;
    let inputs = tree.child("inputs")?;
    let outputs = tree.child("outputs")?;
    let stdout = logs.append_file("stdout")?;
    let stderr = logs.append_file("stderr")?;
    journal["state"] = json!("spawning");
    journal["supervisor_pid"] = json!(process::id());
    job.write_json("launch.json", &journal)?;
    let began = local::now()?;
    let mut launch = Command::new(root.path.join(&entry));
    launch
        .arg(&inputs.path)
        .arg(&outputs.path)
        .current_dir(&work.path)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .env_clear()
        .env("TOOL_RUN_ID", &id)
        .env("TOOL_RUN_DIR", &tree.path)
        .env("TOOL_MODEL_DIR", &root.path)
        .env("HOME", &tree.path)
        .env("PATH", "/usr/bin:/bin");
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
        let blob = publish_file(worker, &key, &reservation, snapshot)?;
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

fn publish_file(
    worker: &Worker,
    key: &str,
    reservation: &Value,
    mut source: impl Read,
) -> Result<String> {
    let upload = worker
        .request(Method::POST, "/uploads")?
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
            "The service reserved a different output fingerprint",
        ));
    }
    let mut remaining = required_number(reservation, "size")?;
    let mut part = 1u32;
    while remaining > 0 {
        let size = remaining.min(PART_SIZE as u64) as usize;
        let mut bytes = vec![0; size];
        source.read_exact(&mut bytes)?;
        let digest = hash(&bytes);
        let reply = worker
            .request(Method::PUT, &format!("/uploads/{upload_id}/parts/{part}"))?
            .part(bytes, &digest)
            .json(&[200])?;
        if reply["part"] != part || reply["size"] != size || reply["sha256"] != digest {
            return Err(Error::local(
                "The service did not acknowledge the exact output part",
            ));
        }
        part += 1;
        remaining -= size as u64;
    }
    let mut verified = worker
        .request(Method::POST, &format!("/uploads/{upload_id}/complete"))?
        .json(&[200, 202])?;
    for _ in 0..100 {
        if verified["state"] == "verified" {
            break;
        }
        thread::sleep(Duration::from_millis(200));
        verified = worker
            .request(Method::GET, &format!("/uploads/{upload_id}"))?
            .json(&[200])?;
    }
    if verified["state"] != "verified"
        || verified["size"] != reservation["size"]
        || verified["sha256"] != reservation["sha256"]
        || verified["upload_id"] != upload_id
        || verified["blob_id"] != blob_id
    {
        return Err(Error::local(
            "The service did not verify the exact output object",
        ));
    }
    Ok(blob_id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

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
