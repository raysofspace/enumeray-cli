use crate::data_tree::{self, Kind, SnapshotPlan, directory_at, split};
use crate::input;
use crate::transfer::{self, Blob};
use crate::local::{self, Dir, canonical, required_id, required_number, required_string};
use crate::net::Session;
use crate::{Error, Output, Result};
use reqwest::Method;
use rustix::fs::Mode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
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
        session.verify()?;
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
    let local_id = format!("r{}", &Uuid::new_v4().simple().to_string()[..12]);
    let name = format!("{}_{local_id}", local::run_stamp()?);
    let staged_name = format!(".run-{}", Uuid::new_v4());
    let idempotency_key = local::unique();
    let mut record = json!({
        "schema_version": 1, "service": session.transport.origin, "user_id": session.user_id,
        "local_id": local_id, "alias": null, "created_at": local::now()?, "share": share, "version_id": version,
        "phase": "frozen", "idempotency_key": idempotency_key,
        "parameters": plan.parameters, "inputs": [], "receipt": null, "observation": null,
        "collection": "absent", "request": null
    });
    {
        let _lock = meta.lock("workspace.lock")?;
        let previous = verify_workspace(&meta, session)?;
        if plan_collision(&runs, &name, &local_id)? {
            return Err(Error::local("Could not allocate a unique run directory"));
        }
        let build = meta.mkdir(&staged_name)?;
        let result: Result<()> = (|| {
            record["inputs"] = plan.freeze(&build.mkdir("inputs")?)?;
            let entries = record["inputs"].as_array().expect("frozen inventory is an array");
            if entries.iter().any(|entry| entry["kind"] == "file") {
                save_reservations(&build, &record)?;
            } else {
                let directories = entries.clone();
                prepare_request(&mut record, directories);
            }
            build.write_json("run.json", &record)?;
            meta.rename(&staged_name, &runs, &name)?;
            if previous.is_none() {
                meta.write_json("workspace.json", &workspace_binding(session, share))?;
            }
            Ok(())
        })();
        if result.is_err() && meta.stat(&staged_name)?.is_some() {
            let _ = std::fs::remove_dir_all(&build.path);
        }
        result?;
    }
    let run = runs.child(&name)?;
    let _run_lock = run.lock("record.lock")?;
    output
        .submission_notice(&local_id, publisher)
        .map_err(|error| error.with_details(event_data(&run, &record, true)))?;
    let admission = (|| {
        if record["phase"] == "frozen" {
            upload_inputs(session, &run, &mut record)?;
        }
        submit_prepared(session, &run, &mut record, &idempotency_key)
    })();
    if let Err(error) = admission {
        return Err(error.with_details(event_data(&run, &record, true)));
    }
    finish_submission(session, &run, &mut record, options.wait, output)
}

fn finish_submission(session: &Session, run: &Dir, record: &mut Value, wait: Wait, output: &Output) -> Result<u8> {
    if !wait.enabled {
        output.emit(
            "result",
            json!({"local_id": record["local_id"], "path": run.path, "receipt": record["receipt"]}),
        )?;
        return Ok(0);
    }
    let collection = wait_for_collection(session, run, record, true, wait.timeout, None);
    finish(collection, run, record, true, wait.require_success, output)
}

fn resume(session: &Session, workspace: &Dir, selector: &str, wait: Wait, output: &Output) -> Result<u8> {
    let meta = open_metadata(workspace)?.ok_or_else(|| Error::local("No Enumeray workspace exists here"))?;
    verify_workspace(&meta, session)?;
    let run = select(&workspace.child("runs")?, selector)?;
    let _lock = run.lock("record.lock")?;
    let mut record = run.json("run.json")?;
    verify_saved(&run, &record, session)?;
    session.verify()?;
    let key = required_id(&record, "idempotency_key")?.to_owned();
    let admission = (|| {
        match record["phase"].as_str() {
            Some("accepted") => return Ok(()),
            Some("prepared") => match submit_prepared(session, &run, &mut record, &key) {
                Ok(()) => return Ok(()),
                Err(error) if error.code == "blob_expired" => {},
                Err(error) => return Err(error),
            },
            _ => {},
        }
        let share = required_string(&record, "share")?;
        let description = crate::access::describe(session, share)?;
        let version = preflight(&description, &Options::default())?;
        if record["version_id"] != version {
            return Err(Error::new(1, "version_changed", "The active version has changed"));
        }
        let bytes = data_tree::inventory(&record["inputs"], false)?.iter()
            .filter_map(|entry| entry.file.as_ref().map(|file| file.size)).sum();
        let ceiling = required_number(&description, "max_input_bytes")?.min(data_tree::MAX_TOTAL);
        if bytes > ceiling {
            return Err(data_tree::limit_error(bytes, ceiling));
        }
        output.submission_notice(required_string(&record, "local_id")?, required_string(&description["publisher"], "email")?)?;
        upload_inputs(session, &run, &mut record)?;
        submit_prepared(session, &run, &mut record, &key)
    })();
    if let Err(error) = admission {
        return Err(error.with_details(event_data(&run, &record, true)));
    }
    finish_submission(session, &run, &mut record, wait, output)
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
    let mut templates = vec![("parameters.json", Some(canonical(&Value::Object(defaults))?))];
    let files = contract["files"].as_object().expect("checked declaration");
    templates.extend(
        files
            .iter()
            .filter(|(_, slot)| slot["required"] != false)
            .map(|(name, slot)| (name.as_str(), (data_tree::declared_kind(slot) == Kind::File).then(Vec::new))),
    );
    if let Some(workspace) = Dir::open_optional(path)? {
        check_init(&workspace, session, share, &templates)?;
    }

    let workspace = Dir::open(path, true)?;
    let meta = workspace.ensure(".enumeray")?;
    let _lock = meta.lock("workspace.lock")?;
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
        if name != "parameters.json" && match files[name]["kind"].as_str() {
            Some("directory") => inputs.child(name)?.names()?.is_empty(),
            _ => inputs.file(name)?.metadata()?.len() == 0,
        } {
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
                    inputs.file(name).map_err(|_| input::bad_path("Unsafe existing template", name))?;
                } else {
                    inputs.child(name).map_err(|_| input::bad_path("Unsafe existing template", name))?;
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
    for (index, entry) in record["inputs"].as_array().expect("frozen inventory is an array").iter().enumerate() {
        if entry["kind"] == "file" {
            transfers.mkdir(&index.to_string())?.write_json("reservation.json", &json!({
                "key": local::unique(), "reservation": reservation(record, entry),
            }))?;
        }
    }
    Ok(())
}

fn upload_inputs(session: &Session, run: &Dir, record: &mut Value) -> Result<()> {
    let raw = record["inputs"].as_array().ok_or_else(Error::corruption)?;
    let entries = data_tree::inventory(&record["inputs"], false)?;
    let inputs = run.child("inputs")?;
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
        let folder = directory_at(&inputs, parent, false)?;
        let frozen = folder.file(name)?;
        if frozen.metadata()?.len() != file.size {
            return Err(Error::corruption());
        }
        let blob = transfer::upload(|method, path| Ok(session.request(method, path)),
            required_id(&saved, "key")?, &expected, frozen, &journal)?;
        attached[index]["blob_id"] = json!(blob);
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
    let mut attempts = 0;
    let receipt = loop {
        attempts += 1;
        match session
            .request(Method::POST, "/runs")
            .key(key)
            .value(&record["request"])?
            .json(&[201])
        {
            Ok(receipt) => break receipt,
            Err(error)
                if error.retryable()
                    && attempts < 3
                    && !matches!(error.code.as_str(), "share_offline" | "queue_full") =>
            {
                thread::sleep(Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    };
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

pub fn collect(
    session: &Session,
    workspace: &Dir,
    selector: &str,
    wait: bool,
    output: &Output,
) -> Result<u8> {
    let meta = open_metadata(workspace)?
        .ok_or_else(|| Error::local("No Enumeray workspace exists here"))?;
    verify_workspace(&meta, session)?;
    let runs = workspace.child("runs")?;
    let run = select(&runs, selector)?;
    let _lock = run.lock("record.lock")?;
    let mut record = run.json("run.json")?;
    verify_saved(&run, &record, session)?;
    session.verify()?;
    let collection = wait_for_collection(session, &run, &mut record, wait, None);
    finish(collection, &run, &record, false, false, output)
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

fn plan_collision(runs: &Dir, name: &str, local_id: &str) -> Result<bool> {
    for entry in runs.names()? {
        if entry == name || entry.ends_with(&format!("_{local_id}")) {
            return Ok(true);
        }
        let state = runs.child(&entry)?.json("run.json")?;
        if state["alias"]
            .as_str()
            .is_some_and(|a| a.eq_ignore_ascii_case(local_id))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn select(runs: &Dir, selector: &str) -> Result<Dir> {
    let mut found = None;
    for name in runs.names()? {
        let dir = runs.child(&name)?;
        let record = dir.json("run.json")?;
        if selector.eq_ignore_ascii_case(resolve_local_id(&record)?)
            || record["alias"]
                .as_str()
                .is_some_and(|alias| selector.eq_ignore_ascii_case(alias))
        {
            if found.is_some() {
                return Err(Error::invalid("Run selection is ambiguous"));
            }
            found = Some(dir);
        }
    }
    found.ok_or_else(|| Error::invalid("No matching run in this workspace"))
}

fn verify_saved(run: &Dir, record: &Value, session: &Session) -> Result<()> {
    let request = &record["request"];
    let receipt = &record["receipt"];
    required_id(receipt, "run_id")?;
    required_id(record, "version_id")?;
    required_id(record, "idempotency_key")?;
    let id = resolve_local_id(record)?;
    if record["schema_version"] != 1
        || record["phase"] != "accepted"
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
        || !request.as_object().is_some_and(|fields| fields.len() == 4)
        || request["share"] != record["share"]
        || request["version_id"] != record["version_id"]
        || request["parameters"] != record["parameters"]
        || receipt["share"] != record["share"]
        || receipt["version_id"] != record["version_id"]
        || receipt["state"] != "queued"
    {
        return Err(Error::local(
            "The saved run does not match its submission, workspace or account",
        ));
    }
    let inputs = run.child("inputs")?;
    if inputs.read("parameters.json", crate::parameters::MAX_BYTES)?
        != canonical(&record["parameters"])?
    {
        return Err(Error::corruption());
    }
    let entries = request["entries"]
        .as_array()
        .filter(|entries| entries.len() <= 1)
        .ok_or_else(|| Error::local("Unsupported saved input inventory"))?;
    let mut metadata = Vec::new();
    let mut names = vec!["parameters.json".to_owned()];
    for entry in entries {
        let path = required_string(entry, "path")?;
        local::portable(path)?;
        if path.contains('/') || local::folded(path) == "parameters.json" || entry["kind"] != "file"
        {
            return Err(Error::local("Unsafe saved input path"));
        }
        let blob = required_id(entry, "blob_id")?;
        let size = required_number(entry, "size")?;
        let digest = required_string(entry, "sha256")?;
        if size > input::MAX_FILE
            || digest.len() != 64
            || !local::lower_hex(digest)
            || !entry.as_object().is_some_and(|fields| fields.len() == 5)
            || !matches_file(
                &inputs,
                &Entry {
                    path,
                    blob,
                    digest,
                    size,
                },
            )?
        {
            return Err(Error::corruption());
        }
        metadata.push(json!({"kind": "file", "path": path, "size": size, "sha256": digest}));
        names.push(path.to_owned());
    }
    names.sort();
    if record["inputs"] != json!(metadata) || inputs.names()? != names {
        return Err(Error::corruption());
    }
    Ok(())
}

fn terminal(state: &Value) -> bool {
    state
        .as_str()
        .is_some_and(|s| matches!(s, "succeeded" | "failed" | "cancelled"))
}

fn wait_for_collection(
    session: &Session,
    run: &Dir,
    record: &mut Value,
    wait: bool,
    timeout: Option<Duration>,
) -> Result<bool> {
    let start = Instant::now();
    let run_id = required_id(&record["receipt"], "run_id")?.to_owned();
    let endpoint = format!("/runs/{run_id}");
    loop {
        let mut request = session.request(Method::GET, &endpoint);
        if let Some(timeout) = timeout {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Ok(false);
            }
            request = request.timeout(remaining.min(Duration::from_secs(30)));
        }
        match request.json(&[200]) {
            Ok(observation) => merge(run, record, observation)?,
            Err(error)
                if error.retryable() && timeout.is_some_and(|limit| start.elapsed() >= limit) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
        if terminal(&record["observation"]["state"]) && !record["observation"]["result"].is_null() {
            let remaining = timeout.map(|limit| limit.saturating_sub(start.elapsed()));
            if remaining.is_some_and(|time| time.is_zero()) {
                return Ok(false);
            }
            if let Err(error) = install(session, run, &record["observation"]["result"], remaining) {
                record["collection"] = json!("partial");
                run.write_json("run.json", record)?;
                return Err(error);
            }
            record["collection"] = json!("verified");
            run.write_json("run.json", record)?;
            return Ok(true);
        }
        if record["observation"]["recovery"]["closed_at"].is_string() {
            return Err(Error::new(
                1,
                "recovery_closed",
                "Recovery closed before a result became available",
            ));
        }
        if !wait {
            return Ok(false);
        }
        thread::sleep(timeout.map_or(Duration::from_millis(200), |limit| {
            Duration::from_millis(200).min(limit.saturating_sub(start.elapsed()))
        }));
    }
}

fn merge(run: &Dir, record: &mut Value, observation: Value) -> Result<()> {
    let receipt = &record["receipt"];
    if ["run_id", "share", "version_id", "accepted_at"]
        .iter()
        .any(|key| receipt[*key] != observation[*key])
        || !observation["state"].as_str().is_some_and(|s| {
            matches!(
                s,
                "queued" | "running" | "unknown" | "succeeded" | "failed" | "cancelled"
            )
        })
        || !observation["logs_closed"].is_boolean()
        || !observation["description"].is_string()
        || !observation
            .get("result")
            .is_some_and(|result| result.is_null() || result.is_object())
    {
        return Err(Error::local(
            "The run observation does not match its accepted receipt",
        ));
    }
    required_id(&observation["publisher"], "user_id")?;
    required_string(&observation["publisher"], "email")?;
    let revision = required_number(&observation, "observation_revision")?;
    let previous = &record["observation"];
    if !previous.is_null() {
        let older = required_number(previous, "observation_revision")?;
        if revision < older || (revision == older && *previous == observation) {
            return Ok(());
        }
        let fixed = ["publisher", "max_output_bytes", "description"];
        let settled = ["started_at", "finished_at", "result", "expires_at"];
        if revision == older
            || fixed.iter().any(|key| previous[*key] != observation[*key])
            || settled
                .iter()
                .any(|key| !previous[*key].is_null() && previous[*key] != observation[*key])
            || (terminal(&previous["state"]) && previous["state"] != observation["state"])
            || (previous["logs_closed"] == true && observation["logs_closed"] != true)
        {
            return Err(Error::new(
                1,
                "revision_conflict",
                "The run observation conflicts with saved facts",
            ));
        }
    }
    record["observation"] = observation;
    run.write_json("run.json", record)
}

struct Entry<'a> {
    path: &'a str,
    blob: &'a str,
    digest: &'a str,
    size: u64,
}

fn install(session: &Session, run: &Dir, result: &Value, limit: Option<Duration>) -> Result<()> {
    let entries = result["entries"]
        .as_array()
        .ok_or_else(|| Error::invalid("Missing result inventory"))?;
    if !result["complete"].is_boolean() {
        return Err(Error::invalid("Invalid result completeness flag"));
    }
    let mut files = Vec::new();
    let mut keys = BTreeSet::new();
    let mut previous = "";
    for entry in entries {
        let path = required_string(entry, "path")?;
        local::portable(path)?;
        if entry["kind"] != "file"
            || path.contains('/')
            || path <= previous
            || !keys.insert(local::folded(path))
        {
            return Err(Error::invalid("Unsafe or unsupported result inventory"));
        }
        previous = path;
        let digest = required_string(entry, "sha256")?;
        let size = required_number(entry, "size")?;
        if digest.len() != 64 || !local::lower_hex(digest) || size > 167_772_160_000 {
            return Err(Error::invalid("Invalid output fingerprint"));
        }
        files.push(Entry {
            path,
            blob: required_id(entry, "blob_id")?,
            digest,
            size,
        });
    }
    let outputs = run.ensure("outputs")?;
    let scratch = run.ensure(".download")?;
    for name in outputs.names()? {
        if !files.iter().any(|file| file.path == name) {
            return Err(Error::local(
                "An existing output conflicts with the finalized inventory",
            ));
        }
    }
    let start = Instant::now();
    for file in files {
        if outputs.stat(file.path)?.is_some() {
            if !matches_file(&outputs, &file)? {
                return Err(Error::local(
                    "An existing output differs from the verified result",
                ));
            }
            continue;
        }
        let staging = local::unique();
        let transfer = (|| {
            let mut request = session.request(Method::GET, &format!("/blobs/{}", file.blob));
            if let Some(limit) = limit {
                request = request.timeout(limit.saturating_sub(start.elapsed()));
            }
            let response = request.send(&[200])?;
            let headers = response.headers();
            if headers
                .get("X-Blob-SHA256")
                .and_then(|value| value.to_str().ok())
                != Some(file.digest)
                || headers
                    .get("Accept-Ranges")
                    .and_then(|value| value.to_str().ok())
                    != Some("bytes")
                || headers
                    .get("Content-Length")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|n| n.parse::<u64>().ok())
                    != Some(file.size)
            {
                return Err(Error::corruption());
            }
            let mut pending = scratch.create_file(&staging, Mode::RUSR | Mode::WUSR)?;
            let (size, digest) = copy_hashed(response.take(file.size + 1), &mut pending)?;
            if size != file.size || digest != file.digest {
                return Err(Error::corruption());
            }
            pending.sync_all()?;
            if !outputs.is_bound_to(run, "outputs")? {
                return Err(Error::local("Output destination changed during collection"));
            }
            scratch.install_file(&staging, &outputs, file.path)
        })();
        if transfer.is_err() {
            let _ = scratch.remove_file(&staging);
        }
        transfer?;
    }
    Ok(())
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

fn matches_file(root: &Dir, file: &Entry<'_>) -> Result<bool> {
    let actual = root.file(file.path)?;
    if actual.metadata()?.len() != file.size {
        return Ok(false);
    }
    let (size, digest) = copy_hashed(actual.take(file.size + 1), io::sink())?;
    Ok(size == file.size && digest == file.digest)
}

fn event_data(run: &Dir, record: &Value, submit: bool) -> Value {
    let mut event = json!({"local_id": record["local_id"], "path": run.path,
        "observation": record["observation"], "collection": record["collection"]});
    if submit && !record["receipt"].is_null() {
        event["receipt"] = record["receipt"].clone();
    }
    event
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
        Err(error) => Err(error.with_details(event)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
