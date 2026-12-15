use crate::collection::{self, conflict};
use crate::data_tree::{self, MAX_RUN_JSON_BYTES};
use crate::local::{self, Dir, canonical, required_string};
use crate::net::Session;
use crate::submission::{self, Collect, observation_order};
use crate::transfer::{self, DownloadLocation, Retry};
use crate::{Error, Output, Result, terminal_line};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;

const RECORD: &str = "result.json";
const BINDING: &str = "binding.json";
const MAX_INPUTS: usize = data_tree::MAX_INVENTORY_JSON_BYTES + crate::parameters::MAX_BYTES + 4096;

pub(crate) fn collect(
    session: &Session,
    base: &Path,
    run: &str,
    options: Collect,
    output: &Output,
) -> Result<u8> {
    let destination = local::resolve(base, options.output.as_deref().unwrap_or(Path::new(run)));
    let destination_text = destination
        .to_str()
        .ok_or_else(|| Error::invalid("The output directory must be UTF-8"))?;
    let mut observation = Value::Null;
    let outcome = Collector::new(session)?.recover(&destination, run, &options, &mut observation);
    let state = match &outcome {
        Ok(true) if options.file.is_some() => "partial",
        Ok(true) => "verified",
        _ => "absent",
    };
    let mut data = json!({"run_id": run, "observation": observation, "collection": state, "path": destination_text});
    match outcome {
        Ok(true) => {
            if let Some(selected) = &options.file {
                data["file_path"] = json!(destination.join("outputs").join(selected));
            }
            output.emit("result", data)?;
            Ok(0)
        }
        Ok(false) => {
            output.emit("pending", data)?;
            Ok(3)
        }
        Err(mut error) => {
            let mut details = error.details.as_object().cloned().unwrap_or_default();
            details.insert("run_id".into(), json!(run));
            if !observation.is_null() {
                details.insert("observation".into(), observation);
            }
            error = error.with_recovery_action(&format!(
                "Retry the same `enumeray collect --run-id {run}` command with its original options."
            ));
            Err(error.with_details(Value::Object(details)))
        }
    }
}

pub(crate) fn render(out: &mut impl Write, data: &Value) -> Result<()> {
    let observation = &data["observation"];
    let destination = terminal_line(required_string(data, "path")?);
    let collection = required_string(data, "collection")?;
    let run = local::required_id(data, "run_id")?;
    writeln!(out, "Service run {run}")?;
    submission::render_execution_status(out, observation)?;
    if collection != "absent" {
        let email = terminal_line(required_string(&observation["publisher"], "email")?);
        writeln!(out, "  Publisher {email}")?;
    }
    if observation["recovery"]["reason"] == "worker_unavailable"
        && observation["recovery"]["closed_at"].is_string()
    {
        writeln!(
            out,
            "  Cancelled before launch because the pinned version stayed unavailable"
        )?;
    }
    writeln!(out, "  Collection {collection} at {destination}")?;
    if let Some(path) = data["file_path"].as_str() {
        writeln!(out, "  File {}", terminal_line(path))?;
    }
    Ok(())
}

struct Collector<'a> {
    session: &'a Session,
    stopped: Arc<AtomicBool>,
}

impl<'a> Collector<'a> {
    fn new(session: &'a Session) -> Result<Self> {
        let stopped = Arc::new(AtomicBool::new(false));
        signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&stopped))?;
        Ok(Self { session, stopped })
    }

    fn get(&self, path: &str, max: usize) -> Result<Value> {
        self.retry().run(|| {
            self.session
                .request(Method::GET, path)
                .interruptible(&self.stopped)
                .collection_observation(max)
        })
    }

    fn retry(&self) -> Retry<'_> {
        Retry::interruptible(&self.stopped)
    }

    fn lock(&self, state: &Dir, name: &str) -> Result<File> {
        loop {
            self.retry().check()?;
            if let Some(lock) = state.try_lock(name)? {
                return Ok(lock);
            }
            self.retry().pause(Duration::from_millis(50))?;
        }
    }

    fn recover(
        &self,
        destination: &Path,
        run: &str,
        options: &Collect,
        observation: &mut Value,
    ) -> Result<bool> {
        let endpoint = format!("/runs/{run}");
        loop {
            let read = self.get(&endpoint, data_tree::MAX_OBSERVATION_JSON_BYTES)?;
            collection::validate_observation(&read)?;
            if read["run_id"] != run {
                return Err(Error::local(
                    "The observation does not match the selected service run",
                ));
            }
            if observation.is_null() || observation_order(observation, &read)? == Ordering::Greater
            {
                *observation = read;
            }
            if !observation["result"].is_null() {
                if !collection::valid_finalized_observation(observation) {
                    return Err(Error::corruption());
                }
                break;
            }
            if observation["recovery"]["closed_at"].is_string() {
                return Err(Error::new(
                    1,
                    "recovery_closed",
                    "Recovery closed before a result became available",
                ));
            }
            if !options.wait {
                return Ok(false);
            }
            self.retry().pause(Duration::from_millis(200))?;
        }
        let manifest = collection::result_entries(&observation["result"])?;
        let entries = collection::select_entries(&manifest, options.file.as_deref())?;
        let metadata = if options.file.is_none() {
            let inputs = self.get(&format!("{endpoint}/inputs"), MAX_INPUTS)?;
            validate_inputs(&inputs, observation)?;
            Some(inputs)
        } else {
            None
        };
        self.install(destination, observation, &entries, metadata.as_ref())?;
        Ok(true)
    }

    fn install(
        &self,
        destination: &Path,
        observation: &Value,
        entries: &[&data_tree::Entry<'_>],
        metadata: Option<&Value>,
    ) -> Result<()> {
        let state_path = &self.session.state_dir;
        if destination.starts_with(state_path) || state_path.starts_with(destination) {
            return Err(conflict());
        }
        let state = Dir::open(state_path, true)?.ensure("recovery")?;
        let key = digest(destination.as_os_str().as_encoded_bytes());
        let _path_lock = self.lock(&state, &format!("{key}.lock"))?;
        let records = state.ensure(&key)?;
        let saved = read_binding(&records)?;
        let existing = Dir::open_optional(destination).map_err(|_| conflict())?;
        if existing.is_none() && saved.is_some() {
            return Err(conflict());
        }
        let root = match existing {
            Some(root) => root,
            None => Dir::open(destination, true).map_err(|_| conflict())?,
        };
        // Different state directories and lexical aliases still lock the same destination inode.
        while !root.try_lock_directory()? {
            self.retry().pause(Duration::from_millis(50))?;
        }
        check_destination(&root)?;
        let binding = Binding::new(self.session, &root, observation)?;
        if saved.as_ref().is_some_and(|saved| saved.binding != binding) {
            return Err(conflict());
        }
        let has_record = existing_record(self.session, &root, observation, metadata)?;
        if saved.is_none() && !has_record && !root.raw_names()?.is_empty() {
            return Err(conflict());
        }
        let existing_outputs = collection::open_outputs(&root, None)?;
        let present =
            collection::preflight(existing_outputs.as_ref(), entries, self.retry(), || {})?;
        self.retry().check()?;
        let stage = match saved {
            Some(saved) => match saved.stage.open(&root, &records)? {
                Some(stage) => stage,
                None if has_record || records.names()? == [BINDING] => {
                    Staging::create(&root, &records, binding)?
                }
                None => return Err(conflict()),
            },
            None => Staging::create(&root, &records, binding)?,
        };
        check_destination(&root)?;
        let outputs = root.ensure("outputs")?;
        collection::bound(&root, &outputs, "", &outputs)?;
        let location = DownloadLocation {
            scope: &root,
            scratch: &stage.directory,
            scratch_parent: &stage.parent,
            records: &records,
        };
        collection::install_entries(
            &root,
            &outputs,
            entries,
            &present,
            self.retry(),
            || {},
            |folder, parent, name, file| {
                transfer::download_at(
                    |method, path| {
                        Ok(self
                            .session
                            .request(method, path)
                            .interruptible(&self.stopped))
                    },
                    location,
                    file,
                    folder,
                    name,
                    self.retry(),
                    || collection::bound(&root, &outputs, parent, folder),
                )
            },
        )?;
        self.retry().check()?;
        if let Some(metadata) = metadata {
            save_result(
                self.session,
                &root,
                &stage,
                observation,
                metadata,
                has_record,
            )?;
            stage.remove()?;
            state.discard_staged_directory(&key, &records)?;
        } else if stage.directory.raw_names()?.is_empty() {
            stage.remove()?;
        }
        Ok(())
    }
}

fn validate_metadata(parameters: &Value, inputs: &Value) -> Result<()> {
    crate::parameters::validate_recovered(parameters)?;
    let entries = data_tree::inventory(inputs, false).map_err(|_| Error::corruption())?;
    if entries
        .iter()
        .any(|entry| local::folded(entry.path) == "parameters.json")
    {
        return Err(Error::corruption());
    }
    Ok(())
}

fn validate_inputs(inputs: &Value, observation: &Value) -> Result<()> {
    if !inputs.as_object().is_some_and(|fields| fields.len() == 4)
        || inputs["run_id"] != observation["run_id"]
        || inputs["version_id"] != observation["version_id"]
    {
        return Err(Error::local(
            "Accepted input metadata does not match the selected run and version",
        ));
    }
    validate_metadata(&inputs["parameters"], &inputs["inputs"])
}

fn existing_record(
    session: &Session,
    root: &Dir,
    observation: &Value,
    metadata: Option<&Value>,
) -> Result<bool> {
    if root
        .names()?
        .iter()
        .any(|name| name != RECORD && local::folded(name) == RECORD)
    {
        return Err(conflict());
    }
    if root.stat(RECORD)?.is_none() {
        return Ok(false);
    }
    let record = root
        .read_data(RECORD, MAX_RUN_JSON_BYTES)
        .and_then(|bytes| local::decode(&bytes))
        .map_err(|_| conflict())?;
    if !record.as_object().is_some_and(|row| row.len() == 6)
        || record["schema_version"] != 1
        || record["service"] != session.transport.origin
        || record["user_id"] != session.user_id
        || validate_metadata(&record["parameters"], &record["inputs"]).is_err()
        || record["observation"]["result"] != observation["result"]
        || !collection::compatible(&record["observation"], observation).map_err(|_| conflict())?
    {
        return Err(conflict());
    }
    if let Some(metadata) = metadata {
        for field in ["parameters", "inputs"] {
            if canonical(&record[field])? != canonical(&metadata[field])? {
                return Err(conflict());
            }
        }
    }
    Ok(true)
}

fn save_result(
    session: &Session,
    root: &Dir,
    stage: &Staging,
    observation: &Value,
    metadata: &Value,
    was_present: bool,
) -> Result<()> {
    check_destination(root)?;
    if existing_record(session, root, observation, Some(metadata))? {
        return root.sync();
    }
    if was_present {
        return Err(conflict());
    }
    let record = json!({"schema_version": 1, "service": session.transport.origin, "user_id": session.user_id,
        "parameters": metadata["parameters"], "inputs": metadata["inputs"], "observation": observation});
    let name = local::unique();
    stage
        .directory
        .write_private_file(&name, &canonical(&record)?)?;
    check_destination(root)?;
    if !stage.directory.is_bound_to(&stage.parent, &stage.name)? {
        return Err(conflict());
    }
    if !stage.directory.install_exclusive(&name, root, RECORD)?
        && !existing_record(session, root, observation, Some(metadata))?
    {
        return Err(conflict());
    }
    root.sync()
}

fn check_destination(root: &Dir) -> Result<()> {
    if !root.same_directory(&Dir::open(&root.path, false).map_err(|_| conflict())?)? {
        return Err(conflict());
    }
    Ok(())
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    service: String,
    account: String,
    run_id: String,
    version_id: String,
    destination: PathBuf,
    identity: (u64, u64),
    inventory: String,
}

impl Binding {
    fn new(session: &Session, root: &Dir, observation: &Value) -> Result<Self> {
        Ok(Self {
            service: session.transport.origin.clone(),
            account: session.user_id.clone(),
            run_id: required_string(observation, "run_id")?.to_owned(),
            version_id: required_string(observation, "version_id")?.to_owned(),
            destination: root.path.clone(),
            identity: identity(root)?,
            inventory: digest(&canonical(&observation["result"])?),
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    binding: Binding,
    stage: StageRecord,
}

fn read_binding(records: &Dir) -> Result<Option<Journal>> {
    if records.stat(BINDING)?.is_none() {
        if !records.raw_names()?.is_empty() {
            return Err(conflict());
        }
        return Ok(None);
    }
    let saved = records.json(BINDING).map_err(|_| conflict())?;
    serde_json::from_value(saved)
        .map(Some)
        .map_err(|_| conflict())
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum StageParent {
    State,
    Sibling,
    MountRoot,
}

impl StageParent {
    fn open(self, root: &Dir, records: &Dir) -> Result<Dir> {
        let parent = match self {
            Self::State => records.child(".")?,
            Self::Sibling => {
                let parent = Dir::open(root.path.parent().ok_or_else(conflict)?, false)?;
                if !root.child("..")?.same_directory(&parent)? {
                    return Err(conflict());
                }
                parent
            }
            Self::MountRoot => root.child(".")?,
        };
        if !parent.same_mount_as(root)? {
            return Err(conflict());
        }
        Ok(parent)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StageRecord {
    placement: StageParent,
    id: String,
    identity: (u64, u64),
}

impl StageRecord {
    fn open(&self, root: &Dir, records: &Dir) -> Result<Option<Staging>> {
        if !local::uuid(&self.id) {
            return Err(conflict());
        }
        let parent = self.placement.open(root, records)?;
        let name = format!(".enumeray-recovery-{}", self.id);
        if parent.stat(&name)?.is_none() {
            return Ok(None);
        }
        let directory = parent.child(&name).map_err(|_| conflict())?;
        if identity(&directory)? != self.identity
            || !directory.same_mount_as(root)?
            || directory.identity()?.st_mode & 0o7777 != 0o700
        {
            return Err(conflict());
        }
        Ok(Some(Staging {
            parent,
            directory,
            name,
        }))
    }
}

struct Staging {
    parent: Dir,
    directory: Dir,
    name: String,
}

impl Staging {
    fn create(root: &Dir, records: &Dir, binding: Binding) -> Result<Self> {
        let placement = if records.same_mount_as(root)? {
            StageParent::State
        } else if root.child("..")?.same_mount_as(root)? {
            StageParent::Sibling
        } else {
            StageParent::MountRoot
        };
        let parent = placement.open(root, records)?;
        let id = local::unique();
        let name = format!(".enumeray-recovery-{id}");
        let directory = parent.mkdir_data_directory(&name)?;
        let stage = StageRecord {
            placement,
            id,
            identity: identity(&directory)?,
        };
        let journal = Journal { binding, stage };
        if let Err(error) = records.write_json(BINDING, &json!(journal)) {
            let _ = parent.discard_staged_directory(&name, &directory);
            return Err(error);
        }
        Ok(Self {
            parent,
            directory,
            name,
        })
    }

    fn remove(&self) -> Result<()> {
        self.parent
            .discard_staged_directory(&self.name, &self.directory)
    }
}

fn identity(directory: &Dir) -> Result<(u64, u64)> {
    let stat = directory.identity()?;
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

fn digest(bytes: &[u8]) -> String {
    local::encode_hex(&Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_inputs_require_the_run_version_and_exact_metadata_shape() {
        let observation = json!({"run_id": "550e8400-e29b-41d4-a716-446655440001",
                                 "version_id": "550e8400-e29b-41d4-a716-446655440002"});
        let valid = json!({"run_id": observation["run_id"], "version_id": observation["version_id"],
                           "parameters": {"threshold": 120}, "inputs": [{"kind": "directory", "path": "empty"}]});
        validate_inputs(&valid, &observation).unwrap();
        for (field, invalid) in [
            ("run_id", observation["version_id"].clone()),
            ("version_id", observation["run_id"].clone()),
            ("parameters", json!({"threshold": [120]})),
            (
                "inputs",
                json!([{"kind": "directory", "path": "parameters.json"}]),
            ),
            (
                "inputs",
                json!([{"kind": "file", "path": "sample.csv", "size": 1,
                "sha256": "0".repeat(64), "blob_id": observation["run_id"]}]),
            ),
        ] {
            let mut metadata = valid.clone();
            metadata[field] = invalid;
            assert!(validate_inputs(&metadata, &observation).is_err(), "{field}");
        }
    }

    #[test]
    fn recovery_staging_survives_reopen_and_rejects_replaced_storage() {
        let base = std::env::temp_dir().canonicalize().unwrap();
        let base = Dir::open(&base, false).unwrap();
        let name = local::unique();
        let fixture = base.mkdir(&name).unwrap();
        let root = fixture.mkdir("destination").unwrap();
        let records = fixture.mkdir("protected-state").unwrap();
        let binding = Binding {
            service: "https://disposable.example.test".into(),
            account: "550e8400-e29b-41d4-a716-446655440001".into(),
            run_id: "550e8400-e29b-41d4-a716-446655440002".into(),
            version_id: "550e8400-e29b-41d4-a716-446655440003".into(),
            destination: root.path.clone(),
            identity: identity(&root).unwrap(),
            inventory: digest(b"disposable fixture inventory"),
        };
        let stage = Staging::create(&root, &records, binding).unwrap();
        assert!(root.raw_names().unwrap().is_empty());
        let saved = read_binding(&records).unwrap().unwrap();
        let reopened = saved.stage.open(&root, &records).unwrap().unwrap();
        assert!(reopened.directory.same_directory(&stage.directory).unwrap());
        stage
            .parent
            .rename(&stage.name, &stage.parent, "moved-stage")
            .unwrap();
        stage.parent.mkdir(&stage.name).unwrap();
        assert!(
            matches!(saved.stage.open(&root, &records), Err(error) if error.code == "file_conflict")
        );
        base.discard_staged_directory(&name, &fixture).unwrap();
    }
}
