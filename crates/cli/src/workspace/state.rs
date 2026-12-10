//! Workspace ownership, atomic allocation, and per-run journals.

use super::{get, invalid};
use crate::config;
use enumeray_client::{EnumerayClient, Error, PreparedRun, RunPurpose, SubmissionReceipt};
use enumeray_contracts::{
    collections::MemberSpec, management::CurrentPublication, models::ScientificDefinition,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::Read,
    path::{Path, PathBuf},
};
use time::{
    OffsetDateTime,
    format_description::{parse_borrowed, well_known::Rfc3339},
};
use uuid::Uuid;

const MAX_JOURNAL_BYTES: u64 = 32 * 1024 * 1024;
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultShare {
    version: u32,
    api_url: String,
    user_id: Uuid,
    share: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum InputPin {
    File {
        size_bytes: u64,
        checksum_sha256: String,
        media_type: String,
    },
    Collection {
        members: Vec<MemberSpec>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OutputPin {
    pub artifact_id: Uuid,
    pub version_id: String,
    pub size_bytes: u64,
    pub checksum_sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub version: u32,
    pub id: String,
    pub name: Option<String>,
    pub created_at: String,
    pub share: String,
    pub api_url: String,
    pub user_id: Uuid,
    pub publication_id: String,
    pub definition: ScientificDefinition,
    pub execution_location: String,
    pub disclosure: String,
    pub parameters: Value,
    pub inputs: BTreeMap<String, InputPin>,
    pub idempotency_key: Uuid,
    #[serde(default)]
    pub uploaded: BTreeMap<String, Value>,
    pub prepared: Option<PreparedRun>,
    pub receipt: Option<SubmissionReceipt>,
    pub outcome: Option<Value>,
    #[serde(default)]
    pub outputs: BTreeMap<String, OutputPin>,
    #[serde(default)]
    pub collection_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_complete: Option<bool>,
}

impl Record {
    pub fn new(
        client: &EnumerayClient,
        user_id: Uuid,
        share: &str,
        publication: CurrentPublication,
        definition: ScientificDefinition,
        name: Option<String>,
        parameters: Value,
    ) -> Self {
        let local = Uuid::new_v4().simple().to_string();
        Self {
            version: VERSION,
            id: format!("r{}", &local[..12]),
            name,
            created_at: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .expect("current UTC timestamp"),
            share: share.to_owned(),
            api_url: client.base_url().to_owned(),
            user_id,
            publication_id: publication.publication_id,
            definition,
            execution_location: publication.execution_location,
            disclosure: publication.disclosure,
            parameters,
            inputs: BTreeMap::new(),
            idempotency_key: Uuid::new_v4(),
            uploaded: BTreeMap::new(),
            prepared: None,
            receipt: None,
            outcome: None,
            outputs: BTreeMap::new(),
            collection_complete: false,
            result_complete: None,
        }
    }

    fn folder_name(&self) -> Result<String, Error> {
        let created = OffsetDateTime::parse(&self.created_at, &Rfc3339)
            .map_err(|_| invalid("Invalid run creation timestamp."))?;
        let format = parse_borrowed::<2>(
            "[year]-[month]-[day]T[hour][minute][second].[subsecond digits:3]Z",
        )
        .expect("valid run timestamp format");
        let label = created
            .format(&format)
            .map_err(|_| invalid("Invalid run timestamp."))?;
        if !valid_id(&self.id) {
            return Err(invalid("Invalid saved run identifier."));
        }
        Ok(format!("{label}_{}", self.id))
    }

    fn check(&self, path: &Path) -> Result<(), Error> {
        if self.version != VERSION
            || self.user_id.is_nil()
            || self.idempotency_key.is_nil()
            || !enumeray_contracts::models::validation::valid_model_id(&self.share)
            || !enumeray_contracts::models::validation::valid_model_id(&self.publication_id)
            || path.file_name().and_then(|name| name.to_str()) != Some(self.folder_name()?.as_str())
        {
            return Err(invalid("Run record conflicts with its workspace identity."));
        }
        if let Some(name) = self.name.as_deref() {
            validate_name(name)?;
        }
        if let Some(prepared) = &self.prepared
            && (prepared.api_url != self.api_url
                || prepared.user_id != self.user_id
                || prepared.idempotency_key != self.idempotency_key.to_string()
                || prepared.request.model_id != self.share
                || prepared.request.expected_publication_id != self.publication_id
                || prepared.request.purpose != RunPurpose::Standard
                || prepared.request.publication_delegation_id.is_some()
                || !enumeray_contracts::numeric::equivalent(
                    &prepared.request.inputs,
                    &self.request_inputs()?,
                ))
        {
            return Err(invalid("Saved request conflicts with its run record."));
        }
        if let Some(receipt) = &self.receipt {
            self.check_receipt(receipt)?;
        }
        Ok(())
    }

    pub fn request_inputs(&self) -> Result<Value, Error> {
        if self.inputs.keys().ne(self.uploaded.keys()) {
            return Err(invalid(
                "Saved input upload inventory is incomplete or conflicting.",
            ));
        }
        let mut effective = self.parameters.clone();
        let parameters = effective
            .as_object_mut()
            .ok_or_else(|| invalid("Saved parameters are invalid."))?;
        for (name, value) in &self.uploaded {
            if parameters.insert(name.clone(), value.clone()).is_some() {
                return Err(invalid("A file upload conflicts with a saved parameter."));
            }
        }
        Ok(effective)
    }

    pub fn check_receipt(&self, receipt: &SubmissionReceipt) -> Result<(), Error> {
        if self.prepared.is_none()
            || receipt.run_id.is_nil()
            || receipt.publication_id != self.publication_id
            || receipt.model_id != self.share
            || receipt.purpose != RunPurpose::Standard
            || receipt.publication_delegation_id.is_some()
            || receipt.state != "queued"
            || OffsetDateTime::parse(&receipt.created_at, &Rfc3339).is_err()
        {
            return Err(invalid(
                "Acceptance receipt conflicts with the prepared run.",
            ));
        }
        Ok(())
    }
}

pub(super) struct Workspace {
    pub root: PathBuf,
}

impl Workspace {
    pub fn open(root: &Path) -> Result<Self, Error> {
        real_directory(root)?;
        Ok(Self {
            root: root.canonicalize()?,
        })
    }

    pub fn create(root: &Path) -> Result<Self, Error> {
        make_directory(root, false)?;
        Self::open(root)
    }

    fn metadata_path(&self) -> PathBuf {
        self.root.join(".enumeray")
    }

    pub fn lock(&self) -> Result<File, Error> {
        let root = self.metadata_path();
        make_directory(&root, true)?;
        let path = root.join("workspace.lock");
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = match options.create_new(true).open(&path) {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                config::require_private(&path)?;
                options.create_new(false).open(&path)?
            }
            Err(error) => return Err(error.into()),
        };
        lock.lock()?;
        Ok(lock)
    }

    pub fn default(&self, client: &EnumerayClient, user: Uuid) -> Result<Option<String>, Error> {
        let root = self.metadata_path();
        if !exists(&root)? {
            return Ok(None);
        }
        crate::analysis::state::private_dir(&root)?;
        let file = root.join("workspace.json");
        if !exists(&file)? {
            return Ok(None);
        }
        let state: DefaultShare = read(&file)?;
        if state.version != VERSION || state.api_url != client.base_url() || state.user_id != user {
            return Err(invalid(
                "This workspace belongs to a different API origin or account.",
            ));
        }
        Ok(Some(state.share))
    }

    pub fn check_default(
        &self,
        client: &EnumerayClient,
        user: Uuid,
        share: &str,
    ) -> Result<(), Error> {
        if self
            .default(client, user)?
            .as_deref()
            .is_some_and(|saved| saved != share)
        {
            return Err(invalid(
                "This workspace already has a different default share.",
            ));
        }
        Ok(())
    }

    pub fn save_default(
        &self,
        client: &EnumerayClient,
        user: Uuid,
        share: &str,
    ) -> Result<(), Error> {
        self.save_default_if_absent(client.base_url(), user, share)
    }

    fn save_default_if_absent(
        &self,
        api_url: &str,
        user_id: Uuid,
        share: &str,
    ) -> Result<(), Error> {
        let file = self.metadata_path().join("workspace.json");
        if exists(&file)? {
            let state: DefaultShare = read(&file)?;
            if state.version != VERSION || state.api_url != api_url || state.user_id != user_id {
                return Err(invalid(
                    "This workspace belongs to a different API origin or account.",
                ));
            }
            return Ok(());
        }
        write(
            &file,
            &DefaultShare {
                version: VERSION,
                api_url: api_url.to_owned(),
                user_id,
                share: share.to_owned(),
            },
            false,
        )
    }

    pub fn allocate(
        &self,
        mut record: Record,
        freeze: impl FnOnce(&Path, &mut Record) -> Result<(), Error>,
    ) -> Result<Run, Error> {
        let root = self.root.join("runs");
        make_directory(&root, false)?;
        let stage = root.join(format!(".staging-{}", Uuid::new_v4()));
        make_directory(&stage, true)?;
        let result = (|| {
            make_directory(&stage.join("inputs"), true)?;
            make_directory(&stage.join("outputs"), true)?;
            make_directory(&stage.join(".enumeray"), true)?;
            freeze(&stage, &mut record)?;
            write(&stage.join("run.json"), &record, false)?;
            File::open(stage.join("inputs"))?.sync_all()?;
            File::open(&stage)?.sync_all()?;

            // Expensive file copies happen before taking the workspace-wide lock.
            let _lock = self.lock()?;
            for run in self.read_runs()? {
                if run.record.id == record.id
                    || run.record.name.as_deref() == Some(&record.id)
                    || record.name.as_deref().is_some_and(|name| {
                        run.record.id == name || run.record.name.as_deref() == Some(name)
                    })
                {
                    return Err(invalid(
                        "That run name or ID is already in use in this workspace.",
                    ));
                }
            }
            self.save_default_if_absent(&record.api_url, record.user_id, &record.share)?;
            let path = root.join(record.folder_name()?);
            if exists(&path)? {
                return Err(invalid("Run folder already exists."));
            }
            fs::rename(&stage, &path)?;
            File::open(&root)?.sync_all()?;
            Ok(Run { path, record })
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(stage);
        }
        result
    }

    fn read_runs(&self) -> Result<Vec<Run>, Error> {
        let root = self.root.join("runs");
        if !exists(&root)? {
            return Ok(Vec::new());
        }
        real_directory(&root)?;
        let mut runs = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            if !name.to_str().is_some_and(looks_like_run) {
                continue;
            }
            runs.push(Run::open(entry.path())?);
        }
        runs.sort_by(|first, second| first.path.cmp(&second.path));
        Ok(runs)
    }

    pub fn runs(&self, client: &EnumerayClient, user: Uuid) -> Result<Vec<Run>, Error> {
        self.default(client, user)?;
        let runs = self.read_runs()?;
        for run in &runs {
            run.authorize(client, user)?;
        }
        Ok(runs)
    }

    pub fn select(
        &self,
        client: &EnumerayClient,
        user: Uuid,
        reference: Option<&str>,
    ) -> Result<Run, Error> {
        let mut runs = self.runs(client, user)?;
        if let Some(reference) = reference {
            return runs
                .into_iter()
                .find(|run| {
                    run.record.id == reference || run.record.name.as_deref() == Some(reference)
                })
                .ok_or_else(|| {
                    invalid("Run not found in this workspace. Use status to list its runs.")
                });
        }
        if runs.len() == 1 {
            return Ok(runs.remove(0));
        }
        if runs.is_empty() {
            return Err(invalid("This workspace has no runs."));
        }
        let references = runs
            .iter()
            .map(|run| run.record.name.as_deref().unwrap_or(&run.record.id))
            .collect::<Vec<_>>()
            .join(", ");
        Err(invalid(format!(
            "Specify a run ID or name. Available runs: {references}"
        )))
    }
}

pub(super) struct Run {
    pub path: PathBuf,
    pub record: Record,
}

impl Run {
    fn open(path: PathBuf) -> Result<Self, Error> {
        for dir in [
            &path,
            &path.join(".enumeray"),
            &path.join("inputs"),
            &path.join("outputs"),
        ] {
            crate::analysis::state::private_dir(dir)?;
        }
        let record: Record = read(&path.join("run.json"))?;
        record.check(&path)?;
        Ok(Self { path, record })
    }

    fn authorize(&self, client: &EnumerayClient, user: Uuid) -> Result<(), Error> {
        if self.record.api_url != client.base_url() || self.record.user_id != user {
            return Err(invalid(
                "This run belongs to a different API origin or account.",
            ));
        }
        Ok(())
    }

    pub fn reload(&mut self, client: &EnumerayClient, user: Uuid) -> Result<(), Error> {
        let reopened = Self::open(self.path.clone())?;
        reopened.authorize(client, user)?;
        if reopened.record.idempotency_key != self.record.idempotency_key {
            return Err(invalid("Run identity changed while opening its journal."));
        }
        self.record = reopened.record;
        Ok(())
    }

    pub fn upload_state(&self, index: usize) -> PathBuf {
        self.path.join(".enumeray").join(format!("upload-{index}"))
    }

    pub fn writer(&self) -> Result<config::PrivateLock, Error> {
        config::lock_private(
            &self.path.join(".enumeray/writer"),
            "A submit or collect command is already updating this run. Retry after it exits.",
        )
    }

    pub fn save(&self) -> Result<(), Error> {
        self.record.check(&self.path)?;
        write(&self.path.join("run.json"), &self.record, true)
    }

    pub fn remote_id(&self) -> Result<Uuid, Error> {
        self.record
            .receipt
            .as_ref()
            .map(|receipt| receipt.run_id)
            .ok_or_else(|| {
                invalid(format!(
                    "Run has no confirmed acceptance. Use submit --resume {}.",
                    self.record.id
                ))
            })
    }

    pub fn validate_observation(&self, observed: &Value) -> Result<(), Error> {
        let id = self.remote_id()?.to_string();
        if observed["run_id"] != id
            || observed["model_id"] != self.record.share
            || observed["publication_id"] != self.record.publication_id
            || observed["created_by_user_id"] != self.record.user_id.to_string()
        {
            return Err(invalid(
                "Service returned observations for a different run.",
            ));
        }
        Ok(())
    }

    pub fn observe(&self, client: &EnumerayClient) -> Result<Option<Value>, Error> {
        let Some(receipt) = &self.record.receipt else {
            return Ok(None);
        };
        let observed = get(client, &["runs", &receipt.run_id.to_string()])?;
        self.validate_observation(&observed)?;
        Ok(Some(observed))
    }

    pub fn summary(&self, observed: Option<Value>) -> Value {
        let current = observed.as_ref().or(self.record.outcome.as_ref());
        json!({
            "run_id": self.record.id,
            "remote_run_id": self.record.receipt.as_ref().map(|receipt| receipt.run_id),
            "path": self.path,
            "created_at": self.record.created_at,
            "share": self.record.share,
            "name": self.record.name,
            "publication_id": self.record.publication_id,
            "state": current.and_then(|run| run["state"].as_str()).unwrap_or(
                if self.record.receipt.is_some() { "queued" }
                else if self.record.prepared.is_some() { "submission_uncertain" }
                else { "pending_submission" }
            ),
            "phase": current.map(|run| &run["phase"]),
            "observation_freshness": current.map(|run| &run["observation_freshness"]),
            "last_observed_at": current.map(|run| &run["last_observed_at"]),
            "cancellation": current.map(|run| &run["cancellation"]),
            "result_available": current.is_some_and(|run| !run["result"].is_null()),
            "collection_complete": self.record.collection_complete,
            "result_complete": self.record.result_complete,
            "observation": current,
        })
    }
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix('r').is_some_and(|hex| {
        hex.len() == 12
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn looks_like_run(name: &str) -> bool {
    name.split_once('_')
        .is_some_and(|(timestamp, id)| timestamp.len() == 22 && valid_id(id))
}

pub(super) fn validate_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 64
        || valid_id(name)
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(invalid(
            "Run name must contain 1–64 letters, digits, dots, dashes, or underscores and must differ from generated IDs.",
        ));
    }
    Ok(())
}

pub(super) fn exists(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn real_directory(path: &Path) -> Result<(), Error> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(invalid(format!(
            "Expected a real directory at {}.",
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn regular_file(path: &Path) -> Result<Metadata, Error> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(invalid(format!(
            "Expected a regular file at {}.",
            path.display()
        )));
    }
    Ok(metadata)
}

pub(super) fn make_directory(path: &Path, private: bool) -> Result<(), Error> {
    if !exists(path)? {
        config::create_private_dir(path)?;
    }
    if private {
        crate::analysis::state::private_dir(path)
    } else {
        real_directory(path)
    }
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> Result<T, Error> {
    config::require_private(path)?;
    let mut buffer = Vec::new();
    File::open(path)?
        .take(MAX_JOURNAL_BYTES + 1)
        .read_to_end(&mut buffer)?;
    if buffer.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(invalid("Saved run journal exceeds its size limit."));
    }
    Ok(serde_json::from_slice(&buffer)?)
}

pub(super) fn write<T: Serialize>(path: &Path, value: &T, replace: bool) -> Result<(), Error> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() as u64 >= MAX_JOURNAL_BYTES {
        return Err(invalid("Run journal exceeds its size limit."));
    }
    bytes.push(b'\n');
    config::write_private_bytes(path, &bytes, replace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_paths_use_distinct_sortable_and_targetable_ids() {
        assert!(looks_like_run("2026-11-25T143205.123Z_raabbcc112233"));
        assert!(!looks_like_run(".staging-01aabbcc112233"));
        assert!(validate_name("baseline-1").is_ok());
        assert!(validate_name("raabbcc112233").is_err());
        assert!(validate_name("../baseline").is_err());
    }
}
