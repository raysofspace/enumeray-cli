//! Filesystem entrypoints share the runner's supervision and transfer evidence.
use super::{Completion, Job, Result, create_private_directory, failure, write_record};
use enumeray_contracts::{
    assignments::results::ResultOutcome,
    collections::{CollectionDeclaration, DeclaredMember, valid_path},
    execution::InstallationDescriptor,
    models::{self, ScientificDefinition},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MARKER: &str = "x-enumeray-file-workspace";
const RUNTIME: &str = "enumeray-filesystem:";
const PYTHON_ENV: &str = "ENUMERAY_SHARE_PYTHON";
const PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";
const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Contract {
    version: u8,
    #[serde(default)]
    python: Option<String>,
    #[serde(default)]
    hooks: Option<Hooks>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hooks {
    status: String,
    #[serde(default)]
    cancel: Option<String>,
    #[serde(default)]
    fetch: Option<String>,
}

fn python_version(value: &str) -> bool {
    value.strip_prefix("3.").is_some_and(|minor| {
        !minor.is_empty()
            && minor.len() <= 2
            && minor.bytes().all(|byte| byte.is_ascii_digit())
            && !minor.starts_with('0')
    })
}

pub(crate) fn python_runtime(descriptor: &InstallationDescriptor) -> Result<Option<&str>> {
    let identity = &descriptor.installation.runtime_identity;
    let Some(runtime) = identity.strip_prefix(RUNTIME) else {
        return Ok(None);
    };
    if descriptor.snapshot_sha256.is_none() || descriptor.slurm_script.is_some() {
        return Err(failure("filesystem entrypoints require an immutable share"));
    }
    if runtime == "executable" {
        return Ok(None);
    }
    runtime
        .strip_prefix("python")
        .filter(|version| python_version(version))
        .map(Some)
        .ok_or_else(|| failure("invalid Python runtime on staged share"))
}

pub(crate) fn resolve_python(
    version: &str,
    environment: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    let explicit = environment.get(PYTHON_ENV).map(PathBuf::from);
    if explicit.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err(failure(
            "the configured share Python executable must be an absolute path",
        ));
    }
    let candidates: Vec<_> = if let Some(path) = explicit {
        vec![path]
    } else {
        let binary = format!("python{version}");
        PATH.split(':')
            .map(|dir| Path::new(dir).join(&binary))
            .chain(std::iter::once(
                Path::new("/opt/homebrew/opt")
                    .join(format!("python@{version}/bin"))
                    .join(&binary),
            ))
            .collect()
    };
    for path in candidates {
        let Ok(path) = fs::canonicalize(path) else {
            continue;
        };
        let observed = crate::connections::run_command(
            Command::new(&path)
                .env_clear()
                .arg("-I")
                .arg("-S")
                .arg("-c")
                .arg("import sys; print('%d.%d' % sys.version_info[:2])"),
            None,
            Duration::from_secs(3),
        )?;
        if observed.successful()
            && std::str::from_utf8(observed.stdout()).is_ok_and(|text| text.trim() == version)
        {
            return Ok(path);
        }
    }
    Err(failure(format!(
        "Python {version} is unavailable on the execution host"
    )))
}

pub(super) fn contract(assignment: &Value) -> Result<Option<Contract>> {
    let definition = &assignment["definition"];
    let identity = definition["runtime_identity"].as_str().unwrap_or_default();
    let Some(value) = definition["input_schema"].get(MARKER) else {
        if identity.starts_with(RUNTIME) {
            return Err(failure("staged filesystem share has no execution contract"));
        }
        return Ok(None);
    };
    let contract: Contract = serde_json::from_value(value.clone())
        .map_err(|_| failure("invalid filesystem contract"))?;
    let descriptor: InstallationDescriptor =
        serde_json::from_value(assignment["descriptor"].clone())
            .map_err(|_| failure("invalid staged share descriptor"))?;
    let python = python_runtime(&descriptor)?;
    if contract.version != 1
        || !identity.starts_with(RUNTIME)
        || identity != descriptor.installation.runtime_identity
        || contract.python.as_deref() != python
        || assignment["requirements"]["driver"] != "process"
    {
        return Err(failure(
            "filesystem contract conflicts with the pinned share",
        ));
    }
    if let Some(hooks) = &contract.hooks {
        for relative in std::iter::once(hooks.status.as_str())
            .chain(hooks.cancel.as_deref())
            .chain(hooks.fetch.as_deref())
        {
            hook_path(Path::new(&descriptor.release_path), relative)?;
        }
    }
    Ok(Some(contract))
}

fn hook_path(release: &Path, relative: &str) -> Result<PathBuf> {
    if !valid_path(relative) {
        return Err(failure("lifecycle hook path is outside the release"));
    }
    let path = crate::artifacts::confined_file(release, relative)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(&path)
            .map_err(|_| failure("lifecycle hook unavailable"))?
            .permissions()
            .mode()
            & 0o111
            == 0
        {
            return Err(failure("lifecycle hook is not executable"));
        }
    }
    Ok(path)
}

fn slot(name: &str) -> Result<&str> {
    if !valid_path(name) || name.contains('/') || name.eq_ignore_ascii_case("parameters.json") {
        return Err(failure(
            "filesystem declaration requires a safe, unreserved name",
        ));
    }
    Ok(name)
}

pub(super) fn stage(directory: &Path, workspace: &Path, assignment: &Value) -> Result<()> {
    for subdir in ["inputs", "outputs", "work", "logs", "state"] {
        create_private_directory(&workspace.join(subdir))?;
    }
    create_private_directory(&workspace.join("staged-inputs"))?;
    crate::artifacts::copy_inputs(
        &directory.join("inputs"),
        &workspace.join("staged-inputs"),
        assignment,
    )?;
    let inputs = workspace.join("inputs");
    let definition: ScientificDefinition = serde_json::from_value(assignment["definition"].clone())
        .map_err(|_| failure("invalid assigned filesystem contract"))?;
    let mut parameters = assignment["inputs"].clone();
    let values = parameters
        .as_object_mut()
        .ok_or_else(|| failure("filesystem parameters must be an object"))?;
    for name in models::files::declarations(&definition)
        .map_err(|_| failure("invalid file input contract"))?
        .keys()
    {
        let name = slot(name)?;
        if let Some(reference) = values.remove(name) {
            let id = reference["artifact_id"]
                .as_str()
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                .ok_or_else(|| failure("invalid staged input reference"))?;
            fs::hard_link(
                workspace.join("staged-inputs").join(id.to_string()),
                inputs.join(name),
            )
            .map_err(|_| failure("cannot stage input under its declared name"))?;
        }
    }
    fs::remove_dir_all(workspace.join("staged-inputs"))
        .map_err(|_| failure("cannot finalize named input files"))?;
    for name in enumeray_contracts::collections::declarations(&definition, false)
        .map_err(|_| failure("invalid collection input contract"))?
        .keys()
    {
        values.remove(slot(name)?);
    }
    crate::collections::prepare_filesystem_inputs(directory, &inputs, assignment)?;
    write_record(&inputs, "parameters.json", &parameters)
}

pub(super) fn configure(command: &mut Command, workspace: &Path, job: &Job) {
    command
        .current_dir(workspace.join("work"))
        .env("PATH", PATH)
        .env(
            "TOOL_RUN_ID",
            job.assignment["run_id"].as_str().unwrap_or_default(),
        )
        .env("TOOL_RUN_DIR", workspace)
        .env("TOOL_MODEL_DIR", release(job));
}

fn release(job: &Job) -> &Path {
    Path::new(
        job.assignment["descriptor"]["release_path"]
            .as_str()
            .unwrap_or_default(),
    )
}

pub(super) fn entrypoint(contract: &Contract, job: &Job) -> Result<Vec<String>> {
    if let Some(version) = &contract.python {
        let python = resolve_python(version, &job.installation.environment)?;
        let python = python
            .to_str()
            .ok_or_else(|| failure("Python executable path is not UTF-8"))?;
        if !job.installation.file_digests.contains_key(python) {
            return Err(failure(
                "Python executable differs from the verified share runtime",
            ));
        }
        let mut argv = vec![python.to_owned()];
        argv.extend(job.installation.argv.iter().cloned());
        Ok(argv)
    } else {
        Ok(job.installation.argv.clone())
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Queued,
    Running,
    Unknown,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    state: State,
}

fn hook(workspace: &Path, job: &Job, path: &str) -> Result<crate::connections::CommandEvidence> {
    let mut command = Command::new(hook_path(release(job), path)?);
    command
        .env_clear()
        .envs(&job.installation.environment)
        .env("HOME", workspace)
        .arg(workspace);
    configure(&mut command, workspace, job);
    crate::connections::run_command(&mut command, None, HOOK_TIMEOUT)
}

pub(super) fn external(contract: &Contract) -> bool {
    contract.hooks.is_some()
}

pub(crate) fn can_cancel(assignment: &Value) -> Result<bool> {
    Ok(contract(assignment)?
        .is_none_or(|contract| contract.hooks.is_none_or(|hooks| hooks.cancel.is_some())))
}

pub(super) fn wait_external(
    contract: &Contract,
    workspace: &Path,
    job: &Job,
    directory: &Path,
) -> Result<ResultOutcome> {
    let hooks = contract
        .hooks
        .as_ref()
        .ok_or_else(|| failure("external status hook is missing"))?;
    let mut requested = false;
    loop {
        let policy = crate::capture::policy(directory)?;
        let _ = crate::capture::collect_named(directory, &job.assignment, &policy, false);
        if let Ok(evidence) = hook(workspace, job, &hooks.status)
            && evidence.successful()
            && let Ok(observation) = serde_json::from_slice::<Observation>(evidence.stdout())
        {
            let outcome = match observation.state {
                State::Succeeded => Some(ResultOutcome::Succeeded),
                State::Failed => Some(ResultOutcome::Failed),
                State::Cancelled => Some(ResultOutcome::Cancelled),
                State::Queued | State::Running | State::Unknown => None,
            };
            if let Some(outcome) = outcome {
                if let Some(fetch) = &hooks.fetch
                    && !hook(workspace, job, fetch)?.successful()
                {
                    return Err(failure(
                        "external work stopped but fetching its output is unresolved",
                    ));
                }
                let _ = crate::capture::collect_named(directory, &job.assignment, &policy, true);
                return Ok(outcome);
            }
        }
        if !requested
            && let Some(cancel) = &hooks.cancel
            && super::user_cancellation(directory, job.launch_intent_id)?
            && let Ok(evidence) = hook(workspace, job, cancel)
        {
            requested = evidence.successful();
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(failure("cannot inspect declared filesystem output")),
    }
}

fn members(
    root: &Path,
    directory: &Path,
    declaration: &CollectionDeclaration,
    files: &mut Vec<DeclaredMember>,
    budget: &mut usize,
) -> Result<()> {
    let invalid = || failure("declared output collection is invalid or exceeds its limits");
    for entry in fs::read_dir(directory).map_err(|_| invalid())? {
        *budget = budget.checked_sub(1).ok_or_else(invalid)?;
        let entry = entry.map_err(|_| invalid())?;
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .filter(|name| valid_path(name))
            .ok_or_else(invalid)?;
        let kind = entry.file_type().map_err(|_| invalid())?;
        if kind.is_dir() {
            members(root, &path, declaration, files, budget)?;
        } else if kind.is_file() && files.len() < declaration.max_members as usize {
            files.push(DeclaredMember {
                path: relative.into(),
                media_type: declaration.media_types[0].clone(),
                scientific_metadata: json!({}),
            });
        } else {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) fn finish(
    workspace: &Path,
    job: &Job,
    mut outcome: ResultOutcome,
    mut error: Option<(&str, &str)>,
) -> Result<Completion> {
    let definition: ScientificDefinition =
        serde_json::from_value(job.assignment["definition"].clone())
            .map_err(|_| failure("invalid assigned filesystem contract"))?;
    let invalid_output = (
        "invalid_result",
        "A declared output is missing, invalid, or outside the workspace.",
    );
    let mut files = BTreeMap::new();
    let mut collections = BTreeMap::new();
    let mut valid = true;
    for (name, declaration) in models::files::output_declarations(&definition)
        .map_err(|_| failure("invalid file output contract"))?
    {
        let path = format!("outputs/{}", slot(&name)?);
        if !exists(&workspace.join(&path))? {
            continue;
        }
        match crate::artifacts::confined_file(workspace, &path)
            .and_then(|output| crate::artifacts::file_digest(&output))
        {
            Ok((size_bytes, sha256)) if size_bytes <= declaration.max_bytes => {
                files.insert(
                    name,
                    crate::artifacts::OutputFile {
                        path,
                        media_type: declaration.media_types[0].clone(),
                        scientific_metadata: json!({}),
                        size_bytes,
                        sha256,
                    },
                );
            }
            _ => valid = false,
        }
    }
    let mut declared_collections = json!({});
    for (name, declaration) in enumeray_contracts::collections::declarations(&definition, true)
        .map_err(|_| failure("invalid directory output contract"))?
    {
        let root = format!("outputs/{}", slot(&name)?);
        let full = workspace.join(&root);
        if !exists(&full)? {
            continue;
        }
        let mut entries = Vec::new();
        let mut budget = (declaration.max_members as usize)
            .saturating_mul(8)
            .saturating_add(32);
        if !fs::symlink_metadata(workspace.join("outputs")).is_ok_and(|data| data.is_dir())
            || !fs::symlink_metadata(&full).is_ok_and(|data| data.is_dir())
            || members(&full, &full, &declaration, &mut entries, &mut budget).is_err()
        {
            valid = false;
            continue;
        }
        let manifest = format!("collection-manifests/{name}.json");
        crate::collections::write(&workspace.join(&manifest), &entries)?;
        declared_collections[&name] = json!({"root": root, "manifest": manifest});
    }
    if declared_collections
        .as_object()
        .is_some_and(|map| !map.is_empty())
    {
        crate::collections::write(
            &workspace.join("result.json"),
            &json!({
                "files": files, "collections": declared_collections,
            }),
        )?;
        match crate::collections::measure(workspace, &job.assignment) {
            Ok(measured) => collections = measured,
            Err(_) => valid = false,
        }
    }
    let placeholder = "00000000-0000-0000-0000-000000000001";
    let file_references: BTreeMap<_, _> = files
        .keys()
        .map(|name| (name, json!({"artifact_id":placeholder})))
        .collect();
    let collection_references: BTreeMap<_, _> = collections
        .keys()
        .map(|name| (name, json!({"collection_id":placeholder})))
        .collect();
    let outputs = json!(
        file_references
            .iter()
            .chain(collection_references.iter())
            .map(|(name, reference)| (*name, reference))
            .collect::<BTreeMap<_, _>>()
    );
    if outcome == ResultOutcome::Succeeded
        && (!valid
            || !models::compile_outputs(&definition)
                .is_ok_and(|validator| validator.is_valid(&outputs)))
    {
        outcome = ResultOutcome::Failed;
        error = Some(invalid_output);
    }
    let failure_details = error.map(|(code, message)| json!({"code":code,"message":message}));
    let report = json!({
        "attempt_id": job.assignment["attempt_id"], "outcome": outcome,
        "execution_terminated": true, "outputs": outputs, "files": file_references,
        "collections": collection_references, "failure": failure_details, "optional_output_failures": {},
    });
    let observed_at = OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .map_err(|_| super::failure("cannot record completion time"))?
        .format(&Rfc3339)
        .map_err(|_| super::failure("cannot encode completion time"))?;
    Ok(Completion {
        files,
        collections,
        scheduler_evidence: None,
        startup_evidence: None,
        observed_at,
        report: super::super::records::TerminalReport::decode(report)?,
    })
}
