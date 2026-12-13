use crate::local::{
    self, Dir, canonical, empty_parameters, hash, required_id, required_number, required_string,
};
use crate::net::{self, Request, Session, Transport};
use crate::publication::{self, Release};
use crate::submission::copy_hashed;
use crate::{Error, Output, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Method;
use rustix::fs::Mode;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use uuid::Uuid;

pub const SUPERVISOR: &str = "enumeray-local-supervisor";
const PART_SIZE: usize = 16 * 1024 * 1024;
const PRIVATE: Mode = Mode::from_bits_truncate(0o600);

#[derive(Clone)]
struct Worker {
    transport: Transport,
    token: String,
    lease: String,
}

impl Worker {
    fn request(&self, method: Method, path: &str) -> Request {
        self.transport
            .request(method, path, &self.token)
            .lease(&self.lease)
    }

    fn renew(&self, body: &Value) -> Result<Value> {
        let renewed = self
            .transport
            .request(Method::PUT, "/worker/lease", &self.token)
            .value(body)?
            .json(&[200])?;
        if required_id(&renewed, "lease_id")? != self.lease {
            return Err(Error::local(
                "The worker lease response changed its identity",
            ));
        }
        Ok(renewed)
    }

    fn inspect(&self, path: &str) -> Result<Value> {
        self.request(Method::GET, path).json(&[200])
    }
}

pub fn serve(session: &Session, project: &Dir, output: &Output) -> Result<u8> {
    let project_meta = project.ensure(".enumeray")?;
    let _project_lock = project_meta.lock("project.lock")?;
    let workers = Dir::open(&session.state_dir, true)?.ensure("workers")?;
    let (binding, home) = prepare_binding(session, &project_meta, &workers)?;
    let _worker_lock = home.lock("worker.lock")?;
    let releases = home.ensure("releases")?;
    let runs = home.ensure("runs")?;
    let release = publication::stage(project, &releases)?;
    let share = required_string(&binding, "share")?;
    let worker_id = required_id(&binding, "worker_id")?;
    session.verify()?;
    if project_meta.stat("project.json")?.is_none() {
        project_meta.write_json("project.json", &binding)?;
    }
    let share_path = format!("/shares/{share}");
    let reserved = session.request(Method::PUT, &share_path).json(&[200])?;
    if reserved["share"] != share
        || (!reserved["worker_id"].is_null() && reserved["worker_id"] != worker_id)
    {
        return Err(Error::local(
            "The service reservation differs from the saved worker binding",
        ));
    }
    let candidate = release.candidate();
    let registration_key = saved_key(&home, "registration.json", &candidate)?;
    let published = session
        .request(Method::POST, &format!("{share_path}/versions"))
        .key(&registration_key)
        .value(&candidate)?
        .json(&[201])?;
    let version = required_id(&published, "version_id")?;
    if published["share"] != share
        || published["digest"] != release.digest
        || !published["trial_id"].is_null()
    {
        return Err(Error::local(
            "The registered candidate differs from the staged release",
        ));
    }
    if !reserved["active_version_id"].is_null() && reserved["active_version_id"] != version {
        return Err(Error::invalid(
            "Replacing a previously published version is unavailable in this development build",
        ));
    }
    let credential = session
        .request(Method::POST, &format!("{share_path}/workers"))
        .value(&json!({"worker_id": worker_id}))?
        .json(&[201])?;
    let token = required_string(&credential, "access_token")?;
    if credential["worker_id"] != worker_id
        || credential["share"] != share
        || !net::bearer_valid(token)
        || token == session.bearer
    {
        return Err(Error::local(
            "The issued worker credential has an invalid binding",
        ));
    }
    let interrupted = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&interrupted))?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&interrupted))?;
    let worker = Worker {
        transport: session.transport.clone(),
        token: token.to_owned(),
        lease: local::unique(),
    };
    let lease = json!({"lease_id": worker.lease, "ready": false});
    home.write_json("lease.json", &lease)?;
    worker.renew(&lease)?;
    let authority = Arc::new(AtomicBool::new(true));
    let (shutdown, quit) = mpsc::channel();
    let renewer = {
        let worker = worker.clone();
        let authority = Arc::clone(&authority);
        thread::spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                quit.recv_timeout(Duration::from_secs(20))
            {
                if worker.renew(&json!({"lease_id": worker.lease})).is_err() {
                    authority.store(false, Ordering::Release);
                    return;
                }
            }
        })
    };
    let result = (|| {
        let queued = recover(&worker, &runs)?;
        let initial_activation = reserved["active_version_id"].is_null();
        let advertised = if initial_activation {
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
        let description = if initial_activation {
            let activation = json!({"expected_version_id": null, "expected_activation_seq": reserved["activation_seq"],
                "worker_id": worker_id, "lease_id": worker.lease, "name": release.name()?, "trial": null});
            let key = saved_key(&home, "activation.json", &activation)?;
            session
                .request(
                    Method::POST,
                    &format!("{share_path}/versions/{version}/activate"),
                )
                .key(&key)
                .value(&activation)?
                .json(&[200])?
        } else {
            session.request(Method::GET, &share_path).json(&[200])?
        };
        if description["version_id"] != version
            || description["share"] != share
            || description["online"] != true
        {
            return Err(Error::local(
                "The expected release did not become available",
            ));
        }
        let name = safe_label(&description)?;
        output.emit(
            "ready",
            json!({"share": share, "version_id": version, "name": name, "online": true,
            "max_queued": serving["max_queued"], "max_input_bytes": serving["max_input_bytes"],
            "max_output_bytes": serving["max_output_bytes"]}),
        )?;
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
    let _ = shutdown.send(());
    let _ = renewer.join();
    let released = worker
        .request(Method::DELETE, "/worker/lease")
        .timeout(Duration::from_secs(5))
        .send(&[204]);
    result?;
    released?;
    output.emit(
        "interrupted",
        json!({"code": "interrupted", "message": "Sharing stopped", "retryable": false}),
    )?;
    Ok(130)
}

fn prepare_binding(session: &Session, project: &Dir, workers: &Dir) -> Result<(Value, Dir)> {
    if project.stat("project.json")?.is_some() {
        let binding = project.json("project.json")?;
        if binding["schema_version"] != 1
            || binding["service"] != session.transport.origin
            || binding["owner_id"] != session.user_id
            || !binding["share"].as_str().is_some_and(local::share_ref)
            || !binding.as_object().is_some_and(|object| object.len() == 5)
        {
            return Err(Error::local(
                "The project is bound to another deployment or account",
            ));
        }
        let path = workers.child(required_id(&binding, "worker_id")?)?;
        if path.json("binding.json")? != binding {
            return Err(Error::local(
                "The saved project binding does not match this host's worker state",
            ));
        }
        return Ok((binding, path));
    }
    let worker_id = local::unique();
    let share = format!("sh_{}", Uuid::new_v4().simple());
    let binding = json!({"schema_version": 1, "service": session.transport.origin, "owner_id": session.user_id,
        "worker_id": worker_id, "share": share});
    let path = workers.mkdir(&worker_id)?;
    path.write_json("binding.json", &binding)?;
    Ok((binding, path))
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

fn safe_label(value: &Value) -> Result<&str> {
    let name = required_string(value, "name")?;
    if name.trim().is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err(Error::invalid("Invalid share name from service"));
    }
    Ok(name)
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
        .request(Method::POST, "/worker/claim")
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
                let process = Command::new(std::env::current_exe()?)
                    .arg0(SUPERVISOR)
                    .args([job.path.as_os_str(), self.release.dir.path.as_os_str()])
                    .process_group(0)
                    .env_clear()
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                match process {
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
            .request(Method::PUT, &format!("{endpoint}/result"))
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

pub fn supervise(job: &Path, release: &Path) -> Result<()> {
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
    let stdout = std::fs::OpenOptions::new()
        .append(true)
        .open(logs.path.join("stdout"))?;
    let stderr = std::fs::OpenOptions::new()
        .append(true)
        .open(logs.path.join("stderr"))?;
    journal["state"] = json!("spawning");
    journal["supervisor_pid"] = json!(process::id());
    job.write_json("launch.json", &journal)?;
    let began = local::now()?;
    let spawned = Command::new(root.path.join(&entry))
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
        .env("PATH", "/usr/bin:/bin")
        .spawn();
    match spawned {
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
        .request(Method::PUT, &format!("{endpoint}/execution"))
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
                .request(Method::PUT, &format!("{endpoint}/logs"))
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
        .request(Method::PUT, &format!("{endpoint}/logs"))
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
        let source = outputs.file(name)?;
        let (size, sha256) = copy_hashed((&source).take(maximum + 1), io::sink())?;
        if size > maximum {
            complete = false;
            continue;
        }
        let after = outputs
            .stat(name)?
            .ok_or_else(|| Error::local("An output disappeared after execution"))?;
        if !local::same_file(&stat, &after) {
            complete = false;
            continue;
        }
        let run = required_id(&assignment["run"], "run_id")?;
        let assigned = required_id(assignment, "assignment_id")?;
        let reservation = json!({"target": {"kind": "output", "run_id": run, "assignment_id": assigned}, "size": size, "sha256": sha256});
        let key = saved_key(&uploads, &format!("{index}.json"), &reservation)?;
        let blob = publish_file(worker, &key, &reservation, outputs.file(name)?)?;
        total += size;
        entries.push(
            json!({"path": name, "kind": "file", "size": size, "sha256": sha256, "blob_id": blob}),
        );
    }
    Ok(json!({"complete": complete, "entries": entries}))
}

fn publish_file(
    worker: &Worker,
    key: &str,
    reservation: &Value,
    mut source: impl Read,
) -> Result<String> {
    let upload = worker
        .request(Method::POST, "/uploads")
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
            .request(Method::PUT, &format!("/uploads/{upload_id}/parts/{part}"))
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
        .request(Method::POST, &format!("/uploads/{upload_id}/complete"))
        .json(&[200, 202])?;
    for _ in 0..100 {
        if verified["state"] == "verified" {
            break;
        }
        thread::sleep(Duration::from_millis(200));
        verified = worker
            .request(Method::GET, &format!("/uploads/{upload_id}"))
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
