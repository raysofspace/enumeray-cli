use crate::collection;
use crate::data_tree::{self, Kind, SnapshotPlan, directory_at, split};
use crate::input;
use crate::local::{self, Dir, canonical, required_id, required_number, required_string};
use crate::net::{
    InterruptibleRequest, Session, check_collection_deadline, check_interrupt, collection_expired,
};
use crate::transfer::{self, Blob};
use crate::{Error, Output, Result};
use reqwest::Method;
use rustix::fs::Mode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub fn is_selector(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

#[derive(Default)]
pub struct Wait {
    pub enabled: bool,
    pub timeout: Option<Duration>,
    pub require_success: bool,
}

#[derive(Default)]
pub struct Options {
    pub resume: Option<String>,
    pub share: Option<String>,
    pub alias: Option<String>,
    pub invite_file: Option<PathBuf>,
    pub input_root: Option<PathBuf>,
    pub expected_version: Option<String>,
    pub sets: Vec<String>,
    pub validate_only: bool,
    pub wait: Wait,
}

pub fn submit(session: &Session, workspace: &Dir, options: Options, output: &Output) -> Result<u8> {
    if let Some(selector) = options.resume.as_deref() {
        return resume(session, workspace, selector, options.wait, output);
    }
    let previous = open_metadata(workspace)?;
    let binding = if let Some(metadata) = &previous {
        verify_workspace(metadata, session)?
    } else {
        None
    };
    let share = options
        .share
        .as_deref()
        .or_else(|| {
            binding
                .as_ref()
                .and_then(|binding| binding["share"].as_str())
        })
        .ok_or_else(|| Error::invalid("Specify a share or submit from an existing workspace"))?;
    if let Some(path) = &options.invite_file {
        crate::access::accept(session, workspace, path, Some(share))?;
    } else {
        transfer::Retry::default().run(|| session.verify_for_submit(None))?;
    }
    let description = crate::access::describe(session, share)?;
    let version = preflight(&description, &options)?;
    let publisher = required_string(&description["publisher"], "email")?;
    let plan = input::inspect(
        workspace,
        options.input_root.as_deref(),
        &session.state_dir,
        &description,
        &options.sets,
    )?;
    if options.validate_only {
        output.emit(
            "result",
            json!({
                "share": share, "version_id": version, "online": description["online"],
                "parameters": plan.parameters, "parameter_sources": plan.sources,
            }),
        )?;
        return Ok(0);
    }
    let meta = workspace.ensure(".enumeray")?;
    let runs = workspace.ensure("runs")?;
    let staged_name = format!(".run-{}", Uuid::new_v4());
    let idempotency_key = local::unique();
    let (run, mut record, admission_lock) = {
        let _lock = meta.wait_for_lock("workspace.lock")?;
        let previous = verify_workspace(&meta, session)?;
        let references = RunReference::read(&runs)?;
        let local_id = allocate_run_id(&references, options.alias.as_deref())?;
        let name = format!("{}_{local_id}", local::run_stamp()?);
        let created_at = local::now()?;
        let build = meta.mkdir_data_directory(&staged_name)?;
        let mut record = json!({
            "schema_version": 1, "service": session.transport.origin, "user_id": session.user_id,
            "local_id": local_id, "alias": options.alias, "created_at": created_at, "share": share,
            "version_id": version, "phase": "frozen", "idempotency_key": idempotency_key,
            "parameters": plan.parameters, "inputs": [], "receipt": null, "observation": null,
            "collection": "absent", "request": null
        });
        let result: Result<(Dir, File)> = (|| {
            record["inputs"] = plan.freeze(&build.mkdir_data_directory("inputs")?)?;
            let entries = record["inputs"]
                .as_array()
                .expect("frozen inventory is an array");
            if entries.iter().any(|entry| entry["kind"] == "file") {
                save_reservations(&build, &record)?;
            } else {
                let directories = entries.clone();
                prepare_request(&mut record, directories);
            }
            build.write_json("run.json", &record)?;
            let (run, lock) = publish_frozen_run(&meta, &staged_name, &build, &runs, &name)?;
            if previous.is_none() {
                meta.write_json("workspace.json", &workspace_binding(session, share))?;
            }
            Ok((run, lock))
        })();
        if result.is_err() {
            let _ = meta.discard_staged_directory(&staged_name, &build);
        }
        let (run, lock) = result?;
        (run, record, lock)
    };
    output
        .submission_notice(resolve_local_id(&record)?, publisher)
        .map_err(|error| error.with_details(event_data(&run, &record, true)))?;
    let admission = (|| {
        if record["phase"] == "frozen" {
            upload_inputs(session, &run, &mut record)?;
        }
        submit_prepared(session, &run, &mut record, &idempotency_key)
    })();
    if let Err(error) = admission {
        return Err(submission_error(error, &run, &record));
    }
    drop(admission_lock);
    let accepted = Instant::now();
    finish_submission(session, &run, &mut record, options.wait, accepted, output)
}

fn publish_frozen_run(
    meta: &Dir,
    staged_name: &str,
    build: &Dir,
    runs: &Dir,
    name: &str,
) -> Result<(Dir, File)> {
    // A concurrent resume can find the alias as soon as the directory is published.
    let lock = build.lock("record.lock")?;
    let run = meta
        .install_owned_directory(staged_name, build, runs, name)?
        .ok_or_else(|| Error::local("The run directory appeared while freezing inputs"))?;
    Ok((run, lock))
}

fn finish_submission(
    session: &Session,
    run: &Dir,
    record: &mut Value,
    wait: Wait,
    accepted: Instant,
    output: &Output,
) -> Result<u8> {
    if !wait.enabled {
        let mut event =
            json!({"local_id": record["local_id"], "path": run.path, "receipt": record["receipt"]});
        if !record["alias"].is_null() {
            event["alias"] = record["alias"].clone();
        }
        output.emit("result", event)?;
        return Ok(0);
    }
    let deadline = wait.timeout.map(|timeout| accepted + timeout);
    let collection = wait_for_collection(session, run, record, true, deadline, None)
        .map(|guard| guard.is_some());
    finish(collection, run, record, true, wait.require_success, output)
}

fn resume(
    session: &Session,
    workspace: &Dir,
    selector: &str,
    wait: Wait,
    output: &Output,
) -> Result<u8> {
    let runs = workspace_runs(workspace, session)?;
    let reference = select(&runs.references, Some(selector))?;
    let run = &runs.open(reference)?;
    // Load the selected record after resolving ambiguity across workspace references.
    let snapshot = run.live_json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)?;
    let loaded = Instant::now();
    reference.check(&snapshot)?;
    // The accepted snapshot supplies the receipt even when collection cannot take the lock.
    let accepted_snapshot = (snapshot["phase"] == "accepted").then_some(loaded);
    let initial_deadline = accepted_snapshot
        .zip(wait.timeout)
        .map(|(loaded, timeout)| loaded + timeout);
    let lock = if let Some(deadline) = initial_deadline {
        verify_saved_record(run, &snapshot, session)?;
        let Some(lock) = run.lock_until("record.lock", deadline)? else {
            return finish(
                Ok(false),
                run,
                &snapshot,
                true,
                wait.require_success,
                output,
            );
        };
        if Instant::now() >= deadline {
            return finish(
                Ok(false),
                run,
                &snapshot,
                true,
                wait.require_success,
                output,
            );
        }
        lock
    } else {
        run.lock("record.lock")?
    };
    let mut record = run.json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)?;
    if accepted_snapshot.is_some()
        && ["phase", "receipt", "request", "idempotency_key"]
            .iter()
            .any(|key| snapshot[*key] != record[*key])
    {
        return Err(Error::corruption());
    }
    drop(snapshot);
    let accepted =
        (record["phase"] == "accepted").then(|| accepted_snapshot.unwrap_or_else(Instant::now));
    let admission_lock = if accepted.is_some() {
        drop(lock);
        None
    } else {
        Some(lock)
    };
    let deadline = accepted
        .zip(wait.timeout)
        .map(|(loaded, timeout)| loaded + timeout);
    let verified = verify_saved(run, &record, session, deadline).and_then(|_| {
        transfer::Retry::collection(deadline)
            .run(|| session.verify_for_submit(deadline))
            .map_err(|error| submission_error(error, run, &record))
    });
    match verified {
        Err(error) if transfer::deadline_reached(&error) => {
            return finish(Ok(false), run, &record, true, wait.require_success, output);
        }
        result => result?,
    }
    let key = required_id(&record, "idempotency_key")?.to_owned();
    let admission = (|| {
        match record["phase"].as_str() {
            Some("accepted") => return Ok(()),
            Some("prepared") => match submit_prepared(session, run, &mut record, &key) {
                Ok(()) => return Ok(()),
                Err(error) if error.code == "blob_expired" => {}
                Err(error) => return Err(error),
            },
            _ => {}
        }
        let share = required_string(&record, "share")?;
        let description = crate::access::describe(session, share)?;
        let version = preflight(&description, &Options::default())?;
        if record["version_id"] != version {
            return Err(Error::new(
                1,
                "version_changed",
                "The active version has changed",
            ));
        }
        let bytes = data_tree::inventory(&record["inputs"], false)?
            .iter()
            .filter_map(|entry| entry.file.as_ref().map(|file| file.size))
            .sum();
        let ceiling = required_number(&description, "max_input_bytes")?.min(data_tree::MAX_TOTAL);
        if bytes > ceiling {
            return Err(data_tree::limit_error(bytes, ceiling));
        }
        output.submission_notice(
            required_string(&record, "local_id")?,
            required_string(&description["publisher"], "email")?,
        )?;
        upload_inputs(session, run, &mut record)?;
        submit_prepared(session, run, &mut record, &key)
    })();
    if let Err(error) = admission {
        return Err(submission_error(error, run, &record));
    }
    drop(admission_lock);
    let accepted = accepted.unwrap_or_else(Instant::now);
    finish_submission(session, run, &mut record, wait, accepted, output)
}

pub fn init(session: &Session, path: &Path, share: &str, output: &Output) -> Result<u8> {
    let description = crate::access::describe(session, share)?;
    let contract = &description["inputs"];
    if !local::input_contract(contract) {
        return Err(Error::invalid("Unsupported input declaration"));
    }
    let schema = &contract["parameters"];
    let properties = schema["properties"]
        .as_object()
        .expect("checked declaration");
    let defaults = properties
        .iter()
        .filter_map(|(name, spec)| {
            spec.get("default")
                .map(|value| (name.clone(), value.clone()))
        })
        .collect();
    let mut templates = vec![(
        "parameters.json",
        Some(canonical(&Value::Object(defaults))?),
    )];
    let files = contract["files"].as_object().expect("checked declaration");
    templates.extend(
        files
            .iter()
            .filter(|(_, slot)| slot["required"] != false)
            .map(|(name, slot)| {
                (
                    name.as_str(),
                    (data_tree::declared_kind(slot) == Kind::File).then(Vec::new),
                )
            }),
    );
    if let Some(workspace) = Dir::open_optional(path)? {
        check_init(&workspace, session, share, &templates)?;
    }

    let workspace = Dir::open(path, true)?;
    let meta = workspace.ensure(".enumeray")?;
    let _lock = meta.wait_for_lock("workspace.lock")?;
    let (bound, existing) = check_init(&workspace, session, share, &templates)?;
    let inputs = workspace.ensure("inputs")?;
    let mut created = Vec::new();
    let mut preserved = Vec::new();
    let mut missing = Vec::new();
    if bound {
        preserved.push(".enumeray/workspace.json".to_owned());
    } else {
        meta.write_json("workspace.json", &workspace_binding(session, share))?;
        created.push(".enumeray/workspace.json".to_owned());
    }
    for (name, contents) in templates {
        let path = format!("inputs/{name}");
        if existing.contains(name) {
            preserved.push(path.clone());
        } else {
            if let Some(contents) = contents {
                inputs.write_new(name, &contents, Mode::RUSR | Mode::WUSR)?;
            } else {
                inputs.mkdir(name)?;
            }
            created.push(path.clone());
        }
        if name != "parameters.json"
            && match files[name]["kind"].as_str() {
                Some("directory") => inputs.child(name)?.names()?.is_empty(),
                _ => inputs.data_file(name)?.metadata()?.len() == 0,
            }
        {
            missing.push(path);
        }
    }
    if let Some(required) = schema["required"].as_array() {
        let editable = inputs.json("parameters.json").ok();
        for name in required {
            let name = name.as_str().expect("checked declaration");
            if editable
                .as_ref()
                .and_then(|value| value.get(name))
                .is_none()
            {
                missing.push(name.to_owned());
            }
        }
    }
    output.initialized(
        json!({"share": share, "path": workspace.path, "created": created, "preserved": preserved, "missing": missing}),
        required_string(&description, "description")?,
    )?;
    Ok(0)
}

fn check_init<'a>(
    workspace: &Dir,
    session: &Session,
    share: &str,
    templates: &[(&'a str, Option<Vec<u8>>)],
) -> Result<(bool, std::collections::BTreeSet<&'a str>)> {
    let mut bound = false;
    if let Some(meta) = open_metadata(workspace)?
        && let Some(binding) = verify_workspace(&meta, session)?
    {
        if binding["share"] != share {
            return Err(Error::local(
                "The workspace default refers to a different share",
            ));
        }
        bound = true;
    }
    let mut existing = std::collections::BTreeSet::new();
    if workspace.stat("inputs")?.is_some() {
        let inputs = workspace.child("inputs")?;
        for (name, contents) in templates {
            if inputs.stat(*name)?.is_some() {
                if contents.is_some() {
                    inputs
                        .file(name)
                        .map_err(|_| input::bad_path("Unsafe existing template", name))?;
                } else {
                    inputs
                        .child(name)
                        .map_err(|_| input::bad_path("Unsafe existing template", name))?;
                }
                existing.insert(*name);
            }
        }
    }
    Ok((bound, existing))
}

fn preflight<'a>(description: &'a Value, options: &Options) -> Result<&'a str> {
    let version = required_id(description, "version_id")?;
    if let Some(expected) = &options.expected_version
        && expected != version
    {
        return Err(
            Error::new(1, "version_changed", "The active version has changed")
                .with_details(json!({"expected_version_id": expected, "version_id": version})),
        );
    }
    if !options.validate_only && description["online"] == false {
        let mut offline = Error::new(
            1,
            "share_offline",
            "The share is offline and closed to new runs",
        );
        offline.retryable = true;
        return Err(offline);
    }
    Ok(version)
}

fn prepare_request(record: &mut Value, entries: Vec<Value>) {
    record["request"] = json!({
        "share": record["share"], "version_id": record["version_id"],
        "parameters": record["parameters"], "entries": entries,
    });
    record["phase"] = json!("prepared");
}

fn reservation(record: &Value, entry: &Value) -> Value {
    json!({"target": {"kind": "input", "share": record["share"], "version_id": record["version_id"]},
           "size": entry["size"], "sha256": entry["sha256"]})
}

fn save_reservations(run: &Dir, record: &Value) -> Result<()> {
    let transfers = run.mkdir("input-transfers")?;
    for (index, entry) in record["inputs"]
        .as_array()
        .expect("frozen inventory is an array")
        .iter()
        .enumerate()
    {
        if entry["kind"] == "file" {
            transfers.mkdir(&index.to_string())?.write_json(
                "reservation.json",
                &json!({
                    "key": local::unique(), "reservation": reservation(record, entry),
                }),
            )?;
        }
    }
    Ok(())
}

fn upload_inputs(session: &Session, run: &Dir, record: &mut Value) -> Result<()> {
    let raw = record["inputs"].as_array().ok_or_else(Error::corruption)?;
    let entries = data_tree::inventory(&record["inputs"], false)?;
    let inputs = directory_at(run, "inputs")?;
    let transfers = run.ensure("input-transfers")?;
    let mut attached = raw.clone();
    for (index, entry) in entries.iter().enumerate() {
        let Some(file) = &entry.file else { continue };
        let journal = transfers.ensure(index.to_string())?;
        let saved = if index == 0 && run.stat("upload.json")?.is_some() {
            run.json("upload.json")?
        } else {
            journal.json("reservation.json")?
        };
        let expected = reservation(record, &raw[index]);
        if saved["reservation"] != expected {
            return Err(Error::corruption());
        }
        let (parent, name) = split(entry.path);
        let folder = directory_at(&inputs, parent)?;
        let frozen = folder.data_file(name)?;
        if frozen.metadata()?.len() != file.size {
            return Err(Error::corruption());
        }
        let key = required_id(&saved, "key")?;
        let expected_blob = (record["phase"] == "prepared")
            .then(|| required_id(&record["request"]["entries"][index], "blob_id"))
            .transpose()?;
        let blob = transfer::upload(
            |method, path| Ok(session.request(method, path)),
            key,
            &expected,
            frozen,
            &journal,
            expected_blob,
            transfer::Retry::default(),
        )?;
        attached[index]["blob_id"] = json!(blob.id);
    }
    if record["phase"] == "prepared" {
        if record["request"]["entries"] != json!(attached) {
            return Err(Error::corruption());
        }
    } else {
        prepare_request(record, attached);
        run.write_json("run.json", record)?;
    }
    Ok(())
}

fn workspace_binding(session: &Session, share: &str) -> Value {
    json!({"schema_version": 1, "service": session.transport.origin, "user_id": session.user_id,
        "share": share})
}

fn submit_prepared(session: &Session, run: &Dir, record: &mut Value, key: &str) -> Result<()> {
    let receipt = transfer::Retry::default().run_if(
        || {
            session
                .request(Method::POST, "/runs")
                .key(key)
                .value(&record["request"])?
                .transfer_json(&[201])
        },
        |error| !matches!(error.code.as_str(), "share_offline" | "queue_full"),
    )?;
    required_id(&receipt, "run_id")?;
    required_string(&receipt, "accepted_at")?;
    if receipt["share"] != record["share"]
        || receipt["version_id"] != record["version_id"]
        || receipt["state"] != "queued"
    {
        return Err(Error::local(
            "The acceptance receipt does not match the prepared run",
        ));
    }
    record["phase"] = json!("accepted");
    record["receipt"] = receipt;
    run.write_json("run.json", record)
}

pub struct Collect {
    pub selector: Option<String>,
    pub wait: bool,
    pub file: Option<String>,
    pub output: Option<PathBuf>,
}

#[derive(Default)]
pub struct Status {
    pub selector: Option<String>,
    pub mode: StatusMode,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum StatusMode {
    #[default]
    Summary,
    Watch,
    Outputs,
}

pub fn status(session: &Session, workspace: &Dir, options: Status, output: &Output) -> Result<u8> {
    let runs = workspace_runs(workspace, session)?;
    let selected = if options.selector.is_some() || options.mode != StatusMode::Summary {
        std::slice::from_ref(select(&runs.references, options.selector.as_deref())?)
    } else {
        runs.references.as_slice()
    };
    let mut entries = Vec::new();
    let mut failure = None;
    for reference in selected {
        let run = &runs.open(reference)?;
        let mut record = run.live_json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)?;
        verify_saved_record(run, &record, session)?;
        reference.check(&record)?;
        if options.mode == StatusMode::Watch {
            return watch_status(session, run, record, output);
        }
        let mut stale = false;
        if record["phase"] == "accepted"
            && let Err(error) = refresh_observation(session, run, &mut record, None)
        {
            stale = true;
            failure.get_or_insert(error);
        }
        entries.push(status_entry(run, &record, stale));
    }
    status_result(output, options.mode, entries, failure)
}

fn status_entry(run: &Dir, record: &Value, stale: bool) -> Value {
    json!({
        "local_id": record["local_id"], "alias": record["alias"], "path": run.path,
        "phase": record["phase"], "version_id": record["version_id"],
        "receipt": record["receipt"], "observation": record["observation"],
        "collection": record["collection"], "stale": stale,
    })
}

fn status_result(
    output: &Output,
    mode: StatusMode,
    entries: Vec<Value>,
    failure: Option<Error>,
) -> Result<u8> {
    let data = json!({"runs": entries});
    let render = |data: Value| {
        if !output.json && mode == StatusMode::Outputs {
            let mut stdout = io::stdout().lock();
            render_status(&mut stdout, &data, true)?;
            stdout.flush().map_err(Into::into)
        } else {
            output.emit("result", data)
        }
    };
    if let Some(mut error) = failure {
        if !output.json {
            render(data.clone())?;
        }
        let mut details = error.details.as_object().cloned().unwrap_or_default();
        details.insert("runs".to_owned(), data["runs"].clone());
        error.status = 1;
        return Err(error.with_details(Value::Object(details)));
    }
    render(data)?;
    Ok(0)
}

fn watch_status(session: &Session, run: &Dir, mut record: Value, output: &Output) -> Result<u8> {
    if record["phase"] != "accepted" {
        return Err(Error::invalid("Watch requires an accepted run"));
    }
    let poll = ObservationPoll::open(session, &record)?;
    let mut last_revision = None;
    loop {
        let result = poll.refresh(run, &mut record, Method::GET);
        if let Err(error) = result {
            if error.status == 130 {
                return Err(error);
            }
            return status_result(
                output,
                StatusMode::Watch,
                vec![status_entry(run, &record, true)],
                Some(error),
            );
        }
        let observation = &record["observation"];
        let revision = required_number(observation, "observation_revision")?;
        let done =
            terminal(&observation["state"]) || observation["recovery"]["closed_at"].is_string();
        if last_revision.is_none_or(|last| revision > last) {
            if output.json || !done {
                output.emit(
                    "status",
                    json!({"runs": [status_entry(run, &record, false)]}),
                )?;
            }
            last_revision = Some(revision);
        }
        if done {
            return status_result(
                output,
                StatusMode::Watch,
                vec![status_entry(run, &record, false)],
                None,
            );
        }
        thread::sleep(Duration::from_millis(200));
    }
}

pub fn cancel(
    session: &Session,
    workspace: &Dir,
    selector: Option<&str>,
    wait: bool,
    output: &Output,
) -> Result<u8> {
    let runs = workspace_runs(workspace, session)?;
    let reference = select(&runs.references, selector)?;
    let run = runs.open(reference)?;
    let mut record = run.live_json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)?;
    verify_saved_record(&run, &record, session)?;
    reference.check(&record)?;
    if record["phase"] != "accepted" {
        return Err(Error::invalid("Cancellation requires an accepted run"));
    }
    let poll = ObservationPoll::open(session, &record)?;
    poll.refresh(&run, &mut record, Method::POST)?;
    if wait {
        while !terminal(&record["observation"]["state"]) {
            if record["observation"]["recovery"]["closed_at"].is_string() {
                return Err(Error::new(
                    1,
                    "recovery_closed",
                    "Run recovery closed before termination",
                ));
            }
            thread::sleep(Duration::from_millis(200));
            poll.refresh(&run, &mut record, Method::GET)?;
        }
    }
    output.emit(
        "result",
        json!({
            "local_id": record["local_id"], "observation": record["observation"],
        }),
    )?;
    Ok(0)
}

pub(crate) fn accepted_log_run(
    session: &Session,
    workspace: &Dir,
    selector: Option<&str>,
) -> Result<(String, String)> {
    let runs = workspace_runs(workspace, session)?;
    let reference = select(&runs.references, selector)?;
    let run = runs.open(reference)?;
    let record = run.live_json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)?;
    verify_saved_record(&run, &record, session)?;
    reference.check(&record)?;
    if record["phase"] != "accepted" {
        return Err(Error::invalid("Logs require an accepted run"));
    }
    Ok((
        resolve_local_id(&record)?.to_owned(),
        required_id(&record["receipt"], "run_id")?.to_owned(),
    ))
}

struct ObservationPoll(InterruptibleRequest<Method>);

impl ObservationPoll {
    fn open(session: &Session, record: &Value) -> Result<Self> {
        let run_id = required_id(&record["receipt"], "run_id")?.to_owned();
        let session = session.clone();
        Ok(Self(InterruptibleRequest::open(
            "Run observation stopped",
            move |method, stopped| {
                request_observation(&session, &run_id, method, None, Some(stopped))
            },
        )?))
    }

    fn refresh(&self, run: &Dir, record: &mut Value, method: Method) -> Result<()> {
        let step = Duration::from_millis(50);
        let observation = self.0.request(method)?;
        loop {
            self.0.check()?;
            if let Some(_lock) = run.lock_until("record.lock", Instant::now() + step)? {
                self.0.check()?;
                reload_accepted(run, record)?;
                self.0.check()?;
                return merge(run, record, observation);
            }
        }
    }
}

fn refresh_observation(
    session: &Session,
    run: &Dir,
    record: &mut Value,
    deadline: Option<Instant>,
) -> Result<()> {
    let run_id = required_id(&record["receipt"], "run_id")?;
    let observation = request_observation(session, run_id, Method::GET, deadline, None)?;
    let _lock = collection_lock(run, "record.lock", deadline)?;
    reload_accepted(run, record)?;
    merge(run, record, observation)
}

pub(crate) fn request_observation(
    session: &Session,
    run_id: &str,
    method: Method,
    deadline: Option<Instant>,
    stopped: Option<&AtomicBool>,
) -> Result<Value> {
    let endpoint = if method == Method::POST {
        format!("/runs/{run_id}/cancel")
    } else {
        format!("/runs/{run_id}")
    };
    transfer::Retry::collection(deadline).run(|| {
        if let Some(stopped) = stopped {
            check_interrupt(stopped, "Run observation stopped")?;
        }
        let mut request = session.request(method.clone(), &endpoint);
        if let Some(deadline) = deadline {
            request = request.collection_until(deadline);
        }
        request.collection_observation(data_tree::MAX_OBSERVATION_JSON_BYTES)
    })
}

fn reload_accepted(run: &Dir, record: &mut Value) -> Result<()> {
    let current = run.json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)?;
    let unchanged = record
        .as_object()
        .zip(current.as_object())
        .is_some_and(|(before, after)| {
            before.len() == after.len()
                && before.iter().all(|(key, value)| {
                    matches!(key.as_str(), "observation" | "collection")
                        || after.get(key) == Some(value)
                })
        });
    if !unchanged
        || !current
            .as_object()
            .is_some_and(|fields| fields.contains_key("observation"))
        || !matches!(
            current["collection"].as_str(),
            Some("absent" | "partial" | "verified")
        )
    {
        return Err(Error::corruption());
    }
    let before = &record["observation"];
    let saved = &current["observation"];
    if !saved.is_null() {
        validate_observation_for_receipt(&current["receipt"], saved)?;
    }
    if !before.is_null() && (saved.is_null() || observation_order(before, saved)? == Ordering::Less)
    {
        return Err(revision_conflict());
    }
    *record = current;
    Ok(())
}

pub(crate) fn render_status(mut out: impl Write, data: &Value, outputs: bool) -> Result<()> {
    for run in data["runs"].as_array().into_iter().flatten() {
        let id = resolve_local_id(run)?;
        let path = crate::terminal_line(required_string(run, "path")?);
        let phase = required_string(run, "phase")?;
        let collection = required_string(run, "collection")?;
        let version = required_id(run, "version_id")?;
        let stale = if run["stale"] == true {
            ", stale observation"
        } else {
            ""
        };
        let alias = run_alias(run)?
            .map(|alias| format!(" ({alias})"))
            .unwrap_or_default();
        writeln!(
            out,
            "{id}{alias} {path} ({phase}, collection {collection}{stale})"
        )?;
        writeln!(out, "  Version {version}")?;
        if let Some(id) = run["receipt"]["run_id"].as_str() {
            let accepted = crate::terminal_line(required_string(&run["receipt"], "accepted_at")?);
            writeln!(out, "  Service run {id}, accepted {accepted}")?;
        }
        let observation = &run["observation"];
        if outputs {
            render_output_inventory(&mut out, observation)?;
        }
        if observation.is_null() {
            continue;
        }
        render_execution_status(&mut out, observation)?;
        for (value, label) in [
            (&observation["recovery"]["deadline"], "Recovery deadline"),
            (&observation["recovery"]["closed_at"], "Recovery closed"),
        ] {
            if let Some(time) = value.as_str() {
                writeln!(out, "  {label} {}", crate::terminal_line(time))?;
            }
        }
        if let Some(message) = worker_outage_message(&observation["recovery"]) {
            writeln!(out, "  {message}")?;
        }
        if !outputs && let Some(expiry) = observation["expires_at"].as_str() {
            writeln!(out, "  Download deadline {}", crate::terminal_line(expiry))?;
        }
    }
    Ok(())
}

pub(crate) fn worker_outage_message(recovery: &Value) -> Option<&'static str> {
    if recovery["reason"] != "worker_unavailable" {
        None
    } else if recovery["closed_at"].is_string() {
        Some("Cancelled before launch because the pinned version stayed unavailable")
    } else if recovery["deadline"].is_string() {
        Some("Waiting for the pinned version to become available on the worker")
    } else {
        None
    }
}

pub(crate) fn empty_result_outage_message(observation: &Value) -> Option<&'static str> {
    let recovery = &observation["recovery"];
    if recovery["closed_at"].is_string()
        && observation["result"]["entries"]
            .as_array()
            .is_some_and(Vec::is_empty)
    {
        worker_outage_message(recovery)
    } else {
        None
    }
}

pub(crate) fn render_execution_status(out: &mut impl Write, observation: &Value) -> Result<()> {
    let execution = crate::terminal_line(required_string(observation, "state")?);
    let cancellation = observation["cancellation"].as_str().unwrap_or("none");
    let logs = if observation["logs_closed"] == true {
        "closed"
    } else {
        "open"
    };
    let result = match observation["result"]["complete"].as_bool() {
        Some(true) => "complete",
        Some(false) => "incomplete",
        None if observation["recovery"]["closed_at"].is_string() => "unavailable",
        None => "pending",
    };
    writeln!(
        out,
        "  Execution {execution}, cancellation {}, logs {logs}, result {result}",
        crate::terminal_line(cancellation)
    )?;
    for (value, label) in [
        (&observation["started_at"], "Started"),
        (&observation["finished_at"], "Finished"),
        (
            &observation["execution_budget"]["deadline"],
            "Execution deadline",
        ),
        (
            &observation["execution_budget"]["requested_at"],
            "Budget cancellation requested",
        ),
    ] {
        if let Some(time) = value.as_str() {
            writeln!(out, "  {label} {}", crate::terminal_line(time))?;
        }
    }
    Ok(())
}

pub(crate) fn render_output_inventory(out: &mut impl Write, observation: &Value) -> Result<()> {
    if let Some(limit) = observation["max_output_bytes"].as_u64() {
        writeln!(out, "  Output file bytes allowed {limit}")?;
    }
    let inventory = &observation["result"];
    if inventory.is_null() {
        let state = if observation["recovery"]["closed_at"].is_string() {
            "unavailable"
        } else {
            "pending"
        };
        writeln!(out, "  Output inventory {state}")?;
    } else {
        let entries = collection::result_entries(inventory)?;
        let completeness = if inventory["complete"] == true {
            "complete"
        } else {
            "incomplete"
        };
        if entries.is_empty() {
            writeln!(out, "  Output inventory {completeness}, empty")?;
        } else {
            writeln!(out, "  Output inventory {completeness}")?;
            for entry in entries {
                let path = crate::terminal_line(entry.path);
                if let Some(file) = entry.file {
                    writeln!(out, "  file {path} ({} bytes)", file.size)?;
                } else {
                    writeln!(out, "  directory {path}")?;
                }
            }
        }
    }
    let deadline = observation["expires_at"]
        .as_str()
        .map(crate::terminal_line)
        .unwrap_or_else(|| "unset".to_owned());
    writeln!(out, "  Download deadline {deadline}")?;
    Ok(())
}

pub fn collect(
    session: &Session,
    workspace: &Dir,
    options: Collect,
    output: &Output,
) -> Result<u8> {
    let runs = workspace_runs(workspace, session)?;
    let chosen = select(&runs.references, options.selector.as_deref())?;
    let run = &runs.open(chosen)?;
    let mut record = run.live_json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)?;
    chosen.check(&record)?;
    verify_saved(run, &record, session, None)?;
    if record["phase"] != "accepted" {
        return Err(Error::invalid("Collect requires an accepted run"));
    }
    session.verify()?;
    let found = wait_for_collection(
        session,
        run,
        &mut record,
        options.wait,
        None,
        options.file.as_deref(),
    );
    match found {
        Ok(Some(_installed)) if options.file.is_some() => {
            let mut data = event_data(run, &record, false);
            data["file_path"] = json!(
                run.path
                    .join("outputs")
                    .join(options.file.expect("selected file"))
            );
            output.emit("result", data)?;
            Ok(0)
        }
        Ok(Some(_installed)) if options.output.is_some() => {
            let path = local::resolve(&workspace.path, &options.output.expect("export path"));
            collection::export(session, workspace, run, &record, &path)
                .map_err(|error| error.with_details(event_data(run, &record, false)))?;
            let mut data = event_data(run, &record, false);
            data["export"] = json!(path);
            output.emit("result", data)?;
            Ok(0)
        }
        result => finish(
            result.map(|guard| guard.is_some()),
            run,
            &record,
            false,
            false,
            output,
        ),
    }
}

fn open_metadata(workspace: &Dir) -> Result<Option<Dir>> {
    workspace
        .stat(".enumeray")?
        .map(|_| workspace.child(".enumeray"))
        .transpose()
}

fn verify_workspace(metadata: &Dir, session: &Session) -> Result<Option<Value>> {
    if metadata.stat("workspace.json")?.is_none() {
        return Ok(None);
    }
    let binding = metadata.json("workspace.json")?;
    if binding["schema_version"] != 1
        || !binding.as_object().is_some_and(|object| object.len() == 4)
        || !binding["share"].as_str().is_some_and(local::share_ref)
    {
        return Err(Error::local("The saved workspace binding is invalid"));
    }
    if binding["service"] != session.transport.origin || binding["user_id"] != session.user_id {
        return Err(Error::binding_mismatch(
            "This workspace is bound to another deployment or account",
            &binding,
            "user_id",
        ));
    }
    Ok(Some(binding))
}

fn resolve_local_id(record: &Value) -> Result<&str> {
    let id = required_string(record, "local_id")?;
    if !id.starts_with('r')
        || !(4..=16).contains(&id.len())
        || !id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    {
        return Err(Error::invalid("Invalid local run ID"));
    }
    Ok(id)
}

fn run_alias(record: &Value) -> Result<Option<&str>> {
    match record.get("alias") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(alias)) if is_selector(alias) => Ok(Some(alias)),
        _ => Err(Error::local("The saved run alias is invalid")),
    }
}

struct RunReference {
    name: String,
    local_id: String,
    alias: Option<String>,
}

impl RunReference {
    fn read(runs: &Dir) -> Result<Vec<Self>> {
        runs.names()?
            .into_iter()
            .map(|name| {
                let directory = runs.child(&name)?;
                let record = directory
                    .live_json_bounded("run.json", data_tree::MAX_RUN_JSON_BYTES)
                    .map_err(|mut error| {
                        error.message = format!(
                            "{} at {}",
                            error.message,
                            crate::terminal_line(
                                &directory.path.join("run.json").display().to_string()
                            )
                        )
                        .into();
                        error
                    })?;
                let local_id = resolve_local_id(&record)?.to_owned();
                if record["schema_version"] != 1
                    || name.rsplit_once('_').is_none_or(|(_, id)| id != local_id)
                {
                    return Err(Error::local(
                        "The saved run identity does not match its directory",
                    ));
                }
                let alias = run_alias(&record)?.map(str::to_owned);
                Ok(Self {
                    name,
                    local_id,
                    alias,
                })
            })
            .collect()
    }

    fn matches_alias(&self, selector: &str) -> bool {
        self.alias
            .as_deref()
            .is_some_and(|alias| alias.eq_ignore_ascii_case(selector))
    }

    fn occupies(&self, name: &str) -> bool {
        self.local_id.eq_ignore_ascii_case(name) || self.matches_alias(name)
    }

    fn check(&self, record: &Value) -> Result<()> {
        if record["local_id"] != self.local_id || run_alias(record)? != self.alias.as_deref() {
            return Err(Error::invalid("The run reference changed while opening"));
        }
        Ok(())
    }
}

struct WorkspaceRuns {
    directory: Option<Dir>,
    references: Vec<RunReference>,
}

impl WorkspaceRuns {
    fn open(&self, reference: &RunReference) -> Result<Dir> {
        self.directory
            .as_ref()
            .ok_or_else(Error::corruption)?
            .child(&reference.name)
    }
}

fn workspace_runs(workspace: &Dir, session: &Session) -> Result<WorkspaceRuns> {
    if let Some(meta) = open_metadata(workspace)? {
        verify_workspace(&meta, session)?;
    }
    let directory = workspace
        .stat("runs")?
        .map(|_| workspace.child("runs"))
        .transpose()?;
    let references = directory
        .as_ref()
        .map(RunReference::read)
        .transpose()?
        .unwrap_or_default();
    Ok(WorkspaceRuns {
        directory,
        references,
    })
}

fn allocate_run_id(occupied: &[RunReference], alias: Option<&str>) -> Result<String> {
    if alias.is_some_and(|name| occupied.iter().any(|entry| entry.occupies(name))) {
        return Err(Error::invalid("The run alias is already in use"));
    }
    loop {
        let id = format!("r{}", &Uuid::new_v4().simple().to_string()[..12]);
        if !alias.is_some_and(|name| name.eq_ignore_ascii_case(&id))
            && !occupied.iter().any(|entry| entry.occupies(&id))
        {
            return Ok(id);
        }
    }
}

fn select<'a>(runs: &'a [RunReference], selector: Option<&str>) -> Result<&'a RunReference> {
    let mut matching = runs.iter().filter(|run| {
        selector.is_none_or(|selector| run.local_id == selector || run.matches_alias(selector))
    });
    let first = matching.next();
    if let Some(first) = first
        && matching.next().is_none()
    {
        return Ok(first);
    }
    let message = match (selector, first) {
        (Some(_), None) => "No matching run in this workspace",
        (Some(_), Some(_)) => "Run selection is ambiguous",
        (None, _) => "Specify exactly one local run",
    };
    let mut error = Error::invalid(message);
    if !runs.is_empty() {
        let refs = runs
            .iter()
            .map(|run| {
                run.alias.as_ref().map_or_else(
                    || run.local_id.clone(),
                    |alias| format!("{alias} ({})", run.local_id),
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        error.message = format!("{message}. Available runs {refs}").into();
    }
    Err(error)
}

fn verify_saved(
    run: &Dir,
    record: &Value,
    session: &Session,
    deadline: Option<Instant>,
) -> Result<()> {
    verify_saved_record(run, record, session)?;
    verify_frozen_inputs(run, record, deadline)
}

fn verify_saved_record(run: &Dir, record: &Value, session: &Session) -> Result<()> {
    required_id(record, "version_id")?;
    required_id(record, "idempotency_key")?;
    let id = resolve_local_id(record)?;
    run_alias(record)?;
    if record["schema_version"] != 1
        || record["service"] != session.transport.origin
        || record["user_id"] != session.user_id
        || !record["share"].as_str().is_some_and(local::share_ref)
        || !record.as_object().is_some_and(|item| item.len() == 16)
        || !run
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(&format!("_{id}")))
        || !record["parameters"].is_object()
    {
        return Err(Error::local(
            "The saved run does not match its submission, workspace or account",
        ));
    }
    let request = &record["request"];
    let receipt = &record["receipt"];
    match record["phase"].as_str() {
        Some("frozen") if request.is_null() && receipt.is_null() => {}
        Some(phase @ ("accepted" | "prepared")) => {
            let sent = request["entries"]
                .as_array()
                .ok_or_else(Error::corruption)?;
            data_tree::inventory(&request["entries"], true)?;
            let mut metadata = sent.clone();
            for row in &mut metadata {
                row.as_object_mut()
                    .expect("validated inventory row")
                    .remove("blob_id");
            }
            if !request.as_object().is_some_and(|fields| fields.len() == 4)
                || request["share"] != record["share"]
                || request["version_id"] != record["version_id"]
                || request["parameters"] != record["parameters"]
                || record["inputs"] != json!(metadata)
            {
                return Err(Error::corruption());
            }
            if phase == "accepted" {
                required_id(receipt, "run_id")?;
                required_string(receipt, "accepted_at")?;
                if receipt["share"] != record["share"]
                    || receipt["version_id"] != record["version_id"]
                    || receipt["state"] != "queued"
                {
                    return Err(Error::corruption());
                }
            } else if !receipt.is_null() {
                return Err(Error::corruption());
            }
        }
        _ => return Err(Error::corruption()),
    }
    if !record["observation"].is_null() {
        validate_observation_for_receipt(receipt, &record["observation"])?;
    }
    Ok(())
}

fn verify_frozen_inputs(run: &Dir, record: &Value, deadline: Option<Instant>) -> Result<()> {
    let check = || check_collection_deadline(deadline);
    check()?;
    let inputs = directory_at(run, "inputs")?;
    check()?;
    if inputs.read_data("parameters.json", crate::parameters::MAX_BYTES)?
        != canonical(&record["parameters"])?
    {
        return Err(Error::corruption());
    }
    let entries = data_tree::inventory(&record["inputs"], false)?;
    let names: Vec<_> = inputs
        .names_checked(check)?
        .into_iter()
        .filter(|name| name != "parameters.json")
        .collect();
    let disk = SnapshotPlan::inspect_checked(&inputs, &names, check)?;
    if disk.len() != entries.len() {
        return Err(Error::corruption());
    }
    for entry in entries {
        check()?;
        if let Some(file) = entry.file {
            let (parent, name) = split(entry.path);
            let folder = directory_at(&inputs, parent)?;
            if !transfer::check_local_until(
                &folder,
                name,
                &Blob {
                    id: "",
                    size: file.size,
                    digest: file.digest,
                },
                deadline,
            )? {
                return Err(Error::corruption());
            }
        } else if disk.kind(entry.path) != Some(Kind::Directory) {
            return Err(Error::corruption());
        }
    }
    check()
}

pub(crate) fn terminal(state: &Value) -> bool {
    state
        .as_str()
        .is_some_and(|s| matches!(s, "succeeded" | "failed" | "cancelled"))
}

fn collection_lock(run: &Dir, name: &str, deadline: Option<Instant>) -> Result<File> {
    match deadline {
        Some(deadline) => run
            .lock_until(name, deadline)?
            .ok_or_else(collection_expired),
        None => run.wait_for_lock(name),
    }
}

fn wait_for_collection(
    session: &Session,
    run: &Dir,
    record: &mut Value,
    wait: bool,
    deadline: Option<Instant>,
    selected: Option<&str>,
) -> Result<Option<File>> {
    loop {
        match refresh_observation(session, run, record, deadline) {
            Ok(()) => {}
            Err(error) if transfer::deadline_reached(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
        if terminal(&record["observation"]["state"]) && !record["observation"]["result"].is_null() {
            let installed_guard = match collection_lock(run, "collection.lock", deadline) {
                Ok(guard) => guard,
                Err(error) if transfer::deadline_reached(&error) => return Ok(None),
                Err(error) => return Err(error),
            };
            let mut output_missing = false;
            let installed = collection::install(
                session,
                run,
                &record["observation"]["result"],
                selected,
                deadline,
                || output_missing = true,
            );
            // Once the budget is spent, record the install only if the lock is free.
            let _record_lock = match collection_lock(run, "record.lock", deadline) {
                Ok(lock) => lock,
                Err(error) if transfer::deadline_reached(&error) => {
                    let Some(lock) = run.try_lock("record.lock")? else {
                        return match installed {
                            Err(error) if !transfer::deadline_reached(&error) => Err(error),
                            _ => Ok(None),
                        };
                    };
                    lock
                }
                Err(error) => return Err(error),
            };
            // A status refresh can have merged a newer observation during I/O.
            reload_accepted(run, record)?;
            let complete =
                save_collection_result(run, record, selected.is_some(), output_missing, installed)?;
            return Ok(complete.then_some(installed_guard));
        }
        if record["observation"]["recovery"]["closed_at"].is_string() {
            return Err(Error::new(
                1,
                "recovery_closed",
                "Recovery closed before a result became available",
            ));
        }
        if !wait {
            return Ok(None);
        }
        let pause = Duration::from_millis(200);
        thread::sleep(deadline.map_or(pause, |end| {
            pause.min(end.saturating_duration_since(Instant::now()))
        }));
    }
}

fn save_collection_result(
    run: &Dir,
    record: &mut Value,
    selective: bool,
    output_missing: bool,
    installed: Result<bool>,
) -> Result<bool> {
    match installed {
        Ok(was_matching) => {
            if !selective {
                record["collection"] = json!("verified");
            } else if output_missing || !was_matching || record["collection"] != "verified" {
                record["collection"] = json!("partial");
            }
            run.write_json("run.json", record)?;
            Ok(true)
        }
        Err(error) => {
            if error.status == 2 {
                return Err(error);
            }
            let pending = transfer::deadline_reached(&error);
            if pending && !output_missing && record["collection"] == "verified" {
                return Ok(false);
            }
            record["collection"] = json!("partial");
            run.write_json("run.json", record)?;
            if pending {
                return Ok(false);
            }
            Err(error)
        }
    }
}

fn validate_observation_for_receipt(receipt: &Value, observation: &Value) -> Result<()> {
    collection::validate_observation(observation)?;
    if ["run_id", "share", "version_id", "accepted_at"]
        .iter()
        .any(|key| receipt[*key] != observation[*key])
    {
        return Err(Error::local(
            "The run observation does not match its accepted receipt",
        ));
    }
    Ok(())
}

fn merge(run: &Dir, record: &mut Value, observation: Value) -> Result<()> {
    let receipt = &record["receipt"];
    validate_observation_for_receipt(receipt, &observation)?;
    let previous = &record["observation"];
    if !previous.is_null() {
        validate_observation_for_receipt(receipt, previous)?;
        if observation_order(previous, &observation)? != Ordering::Greater {
            return Ok(());
        }
    }
    let previous = std::mem::replace(&mut record["observation"], observation);
    if let Err(error) = run.write_json("run.json", record) {
        record["observation"] = previous;
        return Err(error);
    }
    Ok(())
}

pub(crate) fn observation_order(previous: &Value, observation: &Value) -> Result<Ordering> {
    let revision = required_number(observation, "observation_revision")?;
    let older = required_number(previous, "observation_revision")?;
    match revision.cmp(&older) {
        Ordering::Less => return Ok(Ordering::Less),
        Ordering::Equal => {
            return if previous == observation {
                Ok(Ordering::Equal)
            } else {
                Err(revision_conflict())
            };
        }
        Ordering::Greater => {}
    }
    let fixed = [
        "run_id",
        "share",
        "version_id",
        "accepted_at",
        "publisher",
        "max_output_bytes",
        "description",
    ];
    let settled = ["started_at", "finished_at", "result", "expires_at"];
    if fixed.iter().any(|key| previous[*key] != observation[*key])
        || settled
            .iter()
            .any(|key| !previous[*key].is_null() && previous[*key] != observation[*key])
        || (terminal(&previous["state"]) && previous["state"] != observation["state"])
        || (previous["logs_closed"] == true && observation["logs_closed"] != true)
        || previous["execution_budget"]["seconds"] != observation["execution_budget"]["seconds"]
        || ["deadline", "requested_at"].iter().any(|key| {
            !previous["execution_budget"][*key].is_null()
                && previous["execution_budget"][*key] != observation["execution_budget"][*key]
        })
        || (previous["recovery"]["closed_at"].is_string()
            && !closed_run_cancellation_correction(previous, observation))
    {
        return Err(revision_conflict());
    }
    Ok(Ordering::Greater)
}

pub(crate) fn migrated_cancellation(previous: &Value, observation: &Value) -> bool {
    // Migration 0010 fills in the disposition for retained uncancellable runs.
    previous["cancellation"] == "none" && observation["cancellation"] == "unsupported"
}

fn closed_run_cancellation_correction(previous: &Value, observation: &Value) -> bool {
    // Closed runs may acquire the migrated disposition while their evidence stays fixed.
    migrated_cancellation(previous, observation)
        && previous
            .as_object()
            .zip(observation.as_object())
            .is_some_and(|(previous, observation)| {
                previous.len() == observation.len()
                    && previous.iter().all(|(field, value)| {
                        matches!(field.as_str(), "cancellation" | "observation_revision")
                            || observation.get(field) == Some(value)
                    })
            })
}

fn revision_conflict() -> Error {
    Error::new(
        1,
        "revision_conflict",
        "The run observation conflicts with saved facts",
    )
}

pub fn copy_hashed(mut source: impl Read, mut target: impl Write) -> Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut length = 0u64;
    let mut bytes = vec![0; 64 * 1024];
    loop {
        let read = source.read(&mut bytes)?;
        if read == 0 {
            break;
        }
        hasher.update(&bytes[..read]);
        target.write_all(&bytes[..read])?;
        length = length
            .checked_add(read as u64)
            .ok_or_else(|| Error::invalid("File is too large"))?;
    }
    Ok((length, local::encode_hex(&hasher.finalize())))
}

fn event_data(run: &Dir, record: &Value, submit: bool) -> Value {
    let mut event = json!({"local_id": record["local_id"], "path": run.path,
        "observation": record["observation"], "collection": record["collection"]});
    if submit && !record["receipt"].is_null() {
        event["receipt"] = record["receipt"].clone();
        if !record["alias"].is_null() {
            event["alias"] = record["alias"].clone();
        }
    }
    event
}

fn submission_error(mut error: Error, run: &Dir, record: &Value) -> Error {
    let mut data = error.details.as_object().cloned().unwrap_or_default();
    if let Value::Object(event) = event_data(run, record, true) {
        data.extend(event);
    }
    if let Ok(id) = resolve_local_id(record) {
        error =
            error.with_recovery_action(&format!("Resume with `enumeray submit --resume {id}`."));
    }
    error.with_details(Value::Object(data))
}

fn finish(
    result: Result<bool>,
    run: &Dir,
    record: &Value,
    submit: bool,
    successful: bool,
    output: &Output,
) -> Result<u8> {
    let event = event_data(run, record, submit);
    match result {
        Ok(true)
            if successful
                && (record["observation"]["state"] != "succeeded"
                    || record["observation"]["result"]["complete"] != true) =>
        {
            Err(Error::new(
                1,
                "success_required",
                "The collected run did not succeed with a complete result",
            )
            .with_details(event))
        }
        Ok(true) => {
            output.emit("result", event)?;
            Ok(0)
        }
        Ok(false) => {
            output.emit("pending", event)?;
            Ok(3)
        }
        Err(mut error) => {
            if let Ok(id) = resolve_local_id(record) {
                error = error
                    .with_recovery_action(&format!("Resume with `enumeray collect {id} --wait`."));
            }
            Err(error.with_details(event))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::collection_remaining;

    #[test]
    fn frozen_run_alias_stays_private_when_the_record_lock_is_held() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let name = local::unique();
        let workspace = parent.mkdir(&name).unwrap();
        let meta = workspace.mkdir(".enumeray").unwrap();
        let runs = workspace.mkdir("runs").unwrap();
        let staged_name = ".run-123";
        let run_name = "20261211T090000_r123";
        let staged = meta.mkdir(staged_name).unwrap();
        staged
            .write_json(
                "run.json",
                &json!({"schema_version": 1, "local_id": "r123", "alias": "Meter"}),
            )
            .unwrap();

        let before_publication = staged.lock("record.lock").unwrap();
        assert!(publish_frozen_run(&meta, staged_name, &staged, &runs, run_name).is_err());
        let hidden = runs.stat(run_name).unwrap().is_none();
        drop(before_publication);
        if !hidden {
            parent.discard_staged_directory(&name, &workspace).unwrap();
        }
        assert!(
            hidden,
            "the run alias must stay private until fresh admission owns the record lock"
        );

        let (run, admission_lock) =
            publish_frozen_run(&meta, staged_name, &staged, &runs, run_name).unwrap();
        let alias = select(&RunReference::read(&runs).unwrap(), Some("Meter"))
            .unwrap()
            .name
            .clone();
        let reopened = runs.child(&alias).unwrap();
        assert!(reopened.same_directory(&run).unwrap());
        assert!(reopened.try_lock("record.lock").unwrap().is_none());
        drop(admission_lock);
        assert!(reopened.try_lock("record.lock").unwrap().is_some());
        parent.discard_staged_directory(&name, &workspace).unwrap();
    }

    #[test]
    fn invalid_result_observation_preserves_the_saved_run() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let run = parent.mkdir(&local::unique()).unwrap();
        let receipt = json!({
            "run_id": Uuid::new_v4(), "share": "sh_00000000000000000000000000000000",
            "version_id": Uuid::new_v4(), "accepted_at": "2026-01-01T00:00:00Z",
        });
        let mut queued = receipt.clone();
        queued["state"] = json!("queued");
        queued["logs_closed"] = json!(false);
        queued["description"] = json!("Directory run");
        queued["publisher"] = json!({"user_id": Uuid::new_v4(), "email": "owner@example.test"});
        queued["max_output_bytes"] = json!(1024);
        queued["observation_revision"] = json!(1);
        queued["cancellation"] = json!("none");
        queued["started_at"] = Value::Null;
        queued["finished_at"] = Value::Null;
        queued["expires_at"] = Value::Null;
        queued["execution_budget"] = Value::Null;
        queued["recovery"] = Value::Null;
        queued["result"] = Value::Null;
        let mut record = json!({"receipt": receipt, "observation": queued.clone()});
        run.write_json("run.json", &record).unwrap();
        let before = run.read("run.json", 4096).unwrap();

        let mut finalized = queued;
        finalized["state"] = json!("succeeded");
        finalized["finished_at"] = json!("2026-01-01T00:00:01Z");
        finalized["observation_revision"] = json!(2);
        finalized["result"] =
            json!({"complete": true, "entries": [{"kind": "directory", "path": "output/empty"}]});
        let malformed = merge(&run, &mut record, finalized.clone());
        let after = run.read("run.json", 4096).unwrap();
        finalized["result"]["entries"] = json!([
            {"kind": "directory", "path": "output"},
            {"kind": "directory", "path": "output/empty"},
        ]);
        let corrected = merge(&run, &mut record, finalized.clone());
        std::fs::remove_dir_all(&run.path).unwrap();

        assert!(malformed.is_err());
        assert_eq!(after, before);
        corrected.unwrap();
        assert_eq!(record["observation"], finalized);
    }

    #[test]
    fn collection_lock_wait_expires_or_acquires_after_release() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let run = parent.mkdir(&local::unique()).unwrap();
        let held = run.lock("record.lock").unwrap();
        let deadline = Instant::now() + Duration::from_millis(60);
        assert!(run.lock_until("record.lock", deadline).unwrap().is_none());
        assert!(Instant::now() >= deadline);
        assert!(run.lock("record.lock").is_err());
        thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(40));
                drop(held);
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            assert!(run.lock_until("record.lock", deadline).unwrap().is_some());
        });
        assert!(
            run.lock_until("record.lock", Instant::now())
                .unwrap()
                .is_none()
        );
        std::fs::remove_dir_all(&run.path).unwrap();
    }

    #[test]
    fn pending_recheck_preserves_the_durable_verified_collection() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let run = parent.mkdir(&local::unique()).unwrap();
        let accepted = json!({"phase": "accepted", "collection": "verified", "receipt": {"run_id": Uuid::new_v4()}});
        run.write_json("run.json", &accepted).unwrap();
        let before = run.read("run.json", 1024).unwrap();
        let mut record = accepted.clone();
        let deadline = collection_remaining(Instant::now()).unwrap_err();
        let outcome = save_collection_result(&run, &mut record, false, false, Err(deadline));
        let after = run.read("run.json", 1024).unwrap();
        std::fs::remove_dir_all(&run.path).unwrap();
        assert!(!outcome.unwrap());
        assert_eq!(record, accepted);
        assert_eq!(after, before);
        assert_eq!(
            event_data(&run, &record, true)["receipt"],
            accepted["receipt"]
        );
    }

    #[test]
    fn observed_output_integrity_failures_downgrade_a_verified_collection() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let run = parent.mkdir(&local::unique()).unwrap();
        let accepted = json!({"phase": "accepted", "collection": "verified", "receipt": {"run_id": Uuid::new_v4()}});

        for error in [
            collection_remaining(Instant::now()).unwrap_err(),
            Error::new(1, "file_conflict", "An existing output has different bytes"),
        ] {
            let pending = transfer::deadline_reached(&error);
            let mut record = accepted.clone();
            run.write_json("run.json", &record).unwrap();
            let outcome = save_collection_result(&run, &mut record, false, pending, Err(error));
            if pending {
                assert!(!outcome.unwrap());
            } else {
                assert_eq!(outcome.unwrap_err().code, "file_conflict");
            }
            assert_eq!(record["collection"], "partial");
            assert_eq!(record["receipt"], accepted["receipt"]);
            assert_eq!(run.json("run.json").unwrap(), record);
        }
        std::fs::remove_dir_all(&run.path).unwrap();
    }

    #[test]
    fn accepted_resume_bounds_frozen_input_verification() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let run = parent.mkdir(&local::unique()).unwrap();
        let inputs = run.mkdir("inputs").unwrap();
        inputs.write_json("parameters.json", &json!({})).unwrap();
        inputs.write_private_file("sample", b"verified").unwrap();
        let record = json!({
            "phase": "accepted",
            "parameters": {},
            "inputs": [{"path": "sample", "kind": "file", "size": 8, "sha256": local::hash(b"verified")}],
        });
        let expired = verify_frozen_inputs(&run, &record, Some(Instant::now()));
        let verified = verify_frozen_inputs(&run, &record, None);
        std::fs::remove_dir_all(&run.path).unwrap();
        assert!(transfer::deadline_reached(&expired.unwrap_err()));
        assert!(verified.is_ok());
    }

    #[test]
    fn offline_description_yields_retryable_error_before_contract_input_checks() {
        let share = "sh_00000000000000000000000000000000";
        let description = json!({"share": share, "online": false, "version_id": "550e8400-e29b-41d4-a716-446655440000"});
        let error = preflight(&description, &Options::default()).unwrap_err();
        assert_eq!(error.code, "share_offline");
        assert_eq!(error.status, 1);
        assert!(error.retryable());
    }
}
