use crate::local::{
    self, Dir, decode, empty_parameters, required_id, required_number, required_string,
};
use crate::net::Session;
use crate::{Error, Output, Result};
use reqwest::Method;
use rustix::fs::Mode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::Path;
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

pub struct Wait {
    pub enabled: bool,
    pub timeout: Option<Duration>,
    pub require_success: bool,
}

pub fn submit(
    session: &Session,
    workspace: &Dir,
    explicit_share: Option<&str>,
    invite_file: Option<&Path>,
    wait: Wait,
    output: &Output,
) -> Result<u8> {
    let previous = open_metadata(workspace)?;
    let binding = if let Some(metadata) = &previous {
        verify_workspace(metadata, session)?
    } else {
        None
    };
    let share = explicit_share
        .or_else(|| {
            binding
                .as_ref()
                .and_then(|binding| binding["share"].as_str())
        })
        .ok_or_else(|| Error::invalid("Specify a share or submit from an existing workspace"))?;
    if let Some(path) = invite_file {
        crate::access::accept(session, workspace, path, Some(share))?;
    } else {
        session.verify()?;
    }
    let description = session
        .request(Method::GET, &format!("/shares/{share}"))
        .json(&[200])?;
    let (version, publisher) = preflight(&description, share)?;
    validate_inputs(workspace)?;
    let meta = workspace.ensure(".enumeray")?;
    let runs = workspace.ensure("runs")?;
    let local_id = format!("r{}", &Uuid::new_v4().simple().to_string()[..12]);
    let name = format!("{}_{local_id}", local::run_stamp()?);
    let staged_name = format!(".run-{}", Uuid::new_v4());
    let idempotency_key = local::unique();
    let mut record = json!({
        "schema_version": 1, "service": session.transport.origin, "user_id": session.user_id,
        "local_id": local_id, "alias": null, "created_at": local::now()?, "share": share, "version_id": version,
        "phase": "prepared", "idempotency_key": idempotency_key,
        "parameters": {}, "inputs": [], "receipt": null, "observation": null, "collection": "absent",
        "request": {"share": share, "version_id": version, "parameters": {}, "entries": []}
    });
    {
        let _lock = meta.lock("workspace.lock")?;
        if meta.stat("workspace.json")?.is_some() {
            verify_workspace(&meta, session)?;
        } else {
            meta.write_json(
                "workspace.json",
                &json!({"schema_version": 1,
                "service": session.transport.origin, "user_id": session.user_id, "share": share}),
            )?;
        }
        if plan_collision(&runs, &name, &local_id)? {
            return Err(Error::local("Could not allocate a unique run directory"));
        }
        let build = meta.mkdir(&staged_name)?;
        build
            .mkdir("inputs")?
            .write_new("parameters.json", b"{}", Mode::RUSR | Mode::WUSR)?;
        build.write_json("run.json", &record)?;
        meta.rename(&staged_name, &runs, &name)?;
    }
    let run = runs.child(&name)?;
    let _run_lock = run.lock("record.lock")?;
    output
        .submission_notice(&local_id, publisher)
        .map_err(|error| error.with_details(event_data(&run, &record, true)))?;
    let admission = submit_prepared(session, &run, &mut record, &idempotency_key);
    if let Err(error) = admission {
        return Err(error.with_details(event_data(&run, &record, true)));
    }
    if !wait.enabled {
        output.emit(
            "result",
            json!({"local_id": record["local_id"], "path": run.path, "receipt": record["receipt"]}),
        )?;
        return Ok(0);
    }
    let collection = wait_for_collection(session, &run, &mut record, true, wait.timeout);
    finish(
        collection,
        &run,
        &record,
        true,
        wait.require_success,
        output,
    )
}

fn preflight<'a>(description: &'a Value, share: &str) -> Result<(&'a str, &'a str)> {
    let version = required_id(description, "version_id")?;
    if description["share"] != share || !description["online"].is_boolean() {
        return Err(Error::invalid(
            "The share description does not match the requested share",
        ));
    }
    if description["online"] == false {
        let mut offline = Error::new(1, "share_offline", "The share is offline");
        offline.retryable = true;
        return Err(offline);
    }
    if !local::simple_contract(&description["inputs"]) {
        return Err(Error::invalid(
            "The share requires unsupported input or parameter declarations",
        ));
    }
    required_id(&description["publisher"], "user_id")?;
    let publisher = required_string(&description["publisher"], "email")?;
    Ok((version, publisher))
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

fn validate_inputs(workspace: &Dir) -> Result<()> {
    if workspace.stat("inputs")?.is_none() {
        return Ok(());
    }
    let inputs = workspace.child("inputs")?;
    for name in inputs.names()? {
        if name != "parameters.json"
            || !empty_parameters(&decode(&inputs.read(&name, local::JSON_LIMIT)?)?)
        {
            return Err(Error::invalid(
                "This share requires the empty input contract",
            ));
        }
    }
    Ok(())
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
        || !empty_parameters(&record["parameters"])
        || record["inputs"] != json!([])
        || *request
            != json!({"share": record["share"], "version_id": record["version_id"], "parameters": {}, "entries": []})
        || receipt["share"] != record["share"]
        || receipt["version_id"] != record["version_id"]
        || receipt["state"] != "queued"
        || run.child("inputs")?.read("parameters.json", 2)? != b"{}"
    {
        return Err(Error::local(
            "The saved run does not match its submission, workspace or account",
        ));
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
        let error = preflight(&description, share).unwrap_err();
        assert_eq!(error.code, "share_offline");
        assert_eq!(error.status, 1);
        assert!(error.retryable());
    }
}
