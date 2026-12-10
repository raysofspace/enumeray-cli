//! User-facing sharing commands and reproducible local run workspaces.

mod inputs;
mod outputs;
mod state;

use crate::{
    app::{Completion, Failure},
    args::Args,
    config, observation,
};
use enumeray_client::{EnumerayClient, Error, resource_path};
use enumeray_contracts::{
    logs::LogSource,
    management::{AcceptanceReceipt, CurrentPublication, InvitationAcceptance},
    models::{ScientificDefinition, validation::valid_model_id},
};
use serde::Deserialize;
use serde_json::{Value, json};
use state::{Record, Run, Workspace};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(clap::Args)]
pub struct Describe {
    /// Share reference printed by the author.
    pub share: String,
}

#[derive(clap::Args)]
pub struct Init {
    /// Share reference printed by the author.
    pub share: String,
    /// Workspace path, defaulting to the current directory.
    pub path: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct Submit {
    /// Share reference. Omit to use the workspace default or the invitation file's share.
    pub share: Option<String>,
    /// Assign a workspace-local name to this run.
    #[arg(long)]
    pub name: Option<String>,
    /// Read editable input files from this directory. Defaults to inputs/.
    #[arg(long)]
    pub inputs: Option<PathBuf>,
    /// Override a declared parameter with KEY=JSON. May be repeated.
    #[arg(long = "set")]
    pub overrides: Vec<String>,
    /// Redeem a private invitation file for the selected share.
    #[arg(long, value_name = "PATH")]
    pub invite_file: Option<PathBuf>,
    /// Resume the original submission using its frozen inputs and request.
    #[arg(long, value_name = "RUN", conflicts_with_all = ["share", "name", "inputs", "overrides", "invite_file"])]
    pub resume: Option<String>,
    /// Wait for the accepted run and collect its retained outputs.
    #[arg(long)]
    pub wait: bool,
}

#[derive(clap::Args)]
pub struct Status {
    /// Run ID or workspace-local name. Omit to list workspace runs.
    pub run: Option<String>,
    /// Observe one run until it reaches a terminal state.
    #[arg(long)]
    pub watch: bool,
}

#[derive(clap::Args)]
pub struct Logs {
    /// Run ID or workspace-local name. Can be omitted with exactly one run.
    pub run: Option<String>,
    /// Read retained history and follow new output.
    #[arg(long)]
    pub follow: bool,
    /// Select a log stream.
    #[arg(long, value_enum, default_value_t = Stream::All)]
    pub stream: Stream,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Stream {
    Stdout,
    Stderr,
    All,
}

impl From<Stream> for Option<LogSource> {
    fn from(value: Stream) -> Self {
        match value {
            Stream::Stdout => Some(LogSource::Stdout),
            Stream::Stderr => Some(LogSource::Stderr),
            Stream::All => None,
        }
    }
}

/// Include external wrapper logs in the corresponding conventional stream.
pub(crate) fn matches_log_stream(filter: Option<LogSource>, source: LogSource) -> bool {
    filter.is_none_or(|filter| {
        filter == source
            || matches!(
                (filter, source.as_str()),
                (LogSource::Stdout, "model.external_stdout")
                    | (LogSource::Stderr, "model.external_stderr")
            )
    })
}

#[derive(clap::Args)]
pub struct Cancel {
    /// Run ID or workspace-local name. Can be omitted with exactly one run.
    pub run: Option<String>,
    /// Wait until the run reaches a terminal state.
    #[arg(long)]
    pub wait: bool,
}

#[derive(clap::Args)]
pub struct Collect {
    /// Run ID or workspace-local name. Can be omitted with exactly one run.
    pub run: Option<String>,
    /// Export a copy of the results and run record to this directory.
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Wait for the run and its retained results.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Deserialize)]
struct ShareDetail {
    model_id: String,
    name: String,
    description: String,
    can_run: bool,
    current_publication_id: Option<String>,
    current_publication: Option<CurrentPublication>,
}

struct Publication {
    detail: ShareDetail,
    publication: CurrentPublication,
    definition: ScientificDefinition,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

fn invalid_input(error: Error) -> Failure {
    Failure { error, exit: 2 }
}

fn completed(value: Value) -> Completion {
    Completion {
        value: Some(value),
        exit: 0,
    }
}

fn location(args: &Args) -> Result<PathBuf, Error> {
    let path = match &args.directory {
        Some(path) => path.clone(),
        None => std::env::current_dir()?,
    };
    state::real_directory(&path)?;
    Ok(path.canonicalize()?)
}

fn get(client: &EnumerayClient, segments: &[&str]) -> Result<Value, Error> {
    client.get(&resource_path(segments)?)
}

fn publication(client: &EnumerayClient, share: &str) -> Result<Publication, Error> {
    if !valid_model_id(share) {
        return Err(invalid("Invalid share reference."));
    }
    let mut detail: ShareDetail = client.get(&resource_path(&["models", share])?)?;
    let publication = detail
        .current_publication
        .take()
        .ok_or_else(|| invalid("Share has no accessible current version."))?;
    if detail.model_id != share
        || detail.current_publication_id.as_deref() != Some(&publication.publication_id)
        || !valid_model_id(&publication.publication_id)
    {
        return Err(invalid(
            "Service returned inconsistent share version information.",
        ));
    }
    let definition = serde_json::from_value(publication.definition.clone())?;
    Ok(Publication {
        detail,
        publication,
        definition,
    })
}

pub(crate) fn describe(
    _args: &Args,
    client: &EnumerayClient,
    options: &Describe,
) -> Result<Completion, Failure> {
    let selected = publication(client, &options.share)?;
    let template = inputs::template(&selected.definition)?;
    Ok(completed(json!({
        "share": options.share,
        "name": selected.detail.name,
        "description": selected.detail.description,
        "publication_id": selected.publication.publication_id,
        "input_schema": selected.definition.input_schema,
        "output_schema": selected.definition.output_schema,
        "defaults": template.defaults,
        "examples": selected.definition.examples,
        "can_run": selected.detail.can_run,
        "availability": selected.publication.submission_availability,
        "execution_location": selected.publication.execution_location,
        "disclosure": selected.publication.disclosure,
        "capabilities": {"cancellation": true, "retained_logs": true}
    })))
}

pub(crate) fn init(
    args: &Args,
    client: &EnumerayClient,
    options: &Init,
) -> Result<Completion, Failure> {
    let base = location(args)?;
    let root = options
        .path
        .as_ref()
        .map_or_else(|| base.clone(), |path| base.join(path));
    let selected = publication(client, &options.share)?;
    let template = inputs::template(&selected.definition).map_err(invalid_input)?;
    let user = client.me()?.user_id;
    let workspace = Workspace::create(&root)?;
    let _lock = workspace.lock()?;
    workspace.check_default(client, user, &options.share)?;
    let editable = workspace.root.join("inputs");
    state::make_directory(&editable, false)?;
    let parameters = editable.join("parameters.json");
    if !state::exists(&parameters)? {
        state::write(&parameters, &template.defaults, false)?;
    } else {
        state::regular_file(&parameters)?;
    }
    workspace.save_default(client, user, &options.share)?;
    Ok(completed(json!({
        "workspace": workspace.root,
        "share": options.share,
        "parameters_path": parameters,
        "required_parameters": template.required_parameters,
        "required_files": template.required_files,
        "required_collections": template.required_collections
    })))
}

#[derive(Deserialize)]
struct InvitationFile {
    id: Uuid,
    api_url: String,
    model_id: String,
    token: String,
}

fn accept_invitation(
    base: &Path,
    client: &EnumerayClient,
    path: &Path,
    share: Option<&str>,
) -> Result<String, Error> {
    let file = base.join(path);
    config::require_private(&file)?;
    let invitation: InvitationFile =
        config::read_json(&file).map_err(|_| invalid("Invalid private invitation file."))?;
    if invitation.api_url != client.base_url()
        || !valid_model_id(&invitation.model_id)
        || share.is_some_and(|share| share != invitation.model_id)
    {
        return Err(invalid(
            "Invitation belongs to a different share or API origin.",
        ));
    }
    let receipt: AcceptanceReceipt = client
        .post(
            &resource_path(&["models", &invitation.model_id, "invitations", "accept"])?,
            &InvitationAcceptance { token: invitation.token },
        )
        .map_err(|_| invalid("Invitation redemption failed. Check the recipient account, API origin, and invitation expiry."))?;
    if !receipt.accepted || receipt.id != invitation.id {
        return Err(invalid(
            "Service returned an inconsistent invitation acceptance.",
        ));
    }
    Ok(invitation.model_id)
}

pub(crate) fn submit(
    args: &Args,
    client: &EnumerayClient,
    options: &Submit,
) -> Result<Completion, Failure> {
    let root = location(args)?;
    let user = client.me()?.user_id;
    let mut run = if let Some(reference) = options.resume.as_deref() {
        let workspace = Workspace::open(&root)?;
        workspace.select(client, user, Some(reference))?
    } else {
        if let Some(name) = options.name.as_deref() {
            state::validate_name(name).map_err(invalid_input)?;
        }
        let workspace = Workspace::create(&root)?;
        let default = workspace.default(client, user)?;
        let invitation_share = options
            .invite_file
            .as_ref()
            .map(|path| accept_invitation(&root, client, path, options.share.as_deref()))
            .transpose()?;
        let share = options
            .share
            .as_deref()
            .or(invitation_share.as_deref())
            .or(default.as_deref())
            .ok_or_else(|| {
                invalid_input(invalid("Specify a share or initialize a default share."))
            })?;
        let selected = publication(client, share)?;
        if !selected.detail.can_run {
            return Err(invalid("Your account is not authorized to run this share.").into());
        }
        let input_path = options
            .inputs
            .as_ref()
            .map_or_else(|| root.join("inputs"), |path| root.join(path));
        let source = if options.inputs.is_none() && !state::exists(&input_path)? {
            None
        } else {
            Some(input_path.as_path())
        };
        let request = inputs::read(&selected.definition, source, &options.overrides)
            .map_err(invalid_input)?;
        let record = Record::new(
            client,
            user,
            share,
            selected.publication,
            selected.definition,
            options.name.clone(),
            request.parameters.clone(),
        );
        workspace.allocate(record, |folder, record| {
            inputs::freeze(folder, record, source, request)
        })?
    };
    let _lock = run.writer()?;
    run.reload(client, user)?;
    if let Err(error) = inputs::submit(client, &mut run) {
        eprintln!(
            "Run {} retained at {}. Resume with submit --resume {}.",
            run.record.id,
            run.path.display(),
            run.record.id
        );
        return Err(error.into());
    }
    if options.wait {
        return outputs::collect(args, client, &mut run, true, None);
    }
    Ok(completed(run.summary(None)))
}

pub(crate) fn status(
    args: &Args,
    client: &EnumerayClient,
    options: &Status,
) -> Result<Completion, Failure> {
    let workspace = Workspace::open(&location(args)?)?;
    let user = client.me()?.user_id;
    if options.watch || options.run.is_some() {
        let run = workspace.select(client, user, options.run.as_deref())?;
        if options.watch {
            let id = run.remote_id()?.to_string();
            if args.json {
                return observation::watch_workspace(args, client, id);
            }
            let observed = wait(args, client, &run)?;
            return Ok(completed(run.summary(Some(observed))));
        }
        let observed = run.observe(client)?;
        return Ok(completed(run.summary(observed)));
    }
    let mut summaries = Vec::new();
    for run in workspace.runs(client, user)? {
        let observed = run.observe(client)?;
        summaries.push(run.summary(observed));
    }
    Ok(completed(
        json!({"workspace":workspace.root,"runs":summaries}),
    ))
}

pub(crate) fn logs(
    args: &Args,
    client: &EnumerayClient,
    options: &Logs,
) -> Result<Completion, Failure> {
    let workspace = Workspace::open(&location(args)?)?;
    let run = workspace.select(client, client.me()?.user_id, options.run.as_deref())?;
    let id = run.remote_id()?.to_string();
    let filter = options.stream.into();
    if options.follow {
        return observation::follow_workspace(args, client, id, filter);
    }
    let path = resource_path(&["runs", &id, "logs"])?;
    let mut entries = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = std::collections::BTreeSet::new();
    let retention = loop {
        let url = cursor
            .as_deref()
            .map_or_else(|| path.clone(), |cursor| format!("{path}?cursor={cursor}"));
        let page: enumeray_client::observation::LogHistory = client.get(&url)?;
        entries.extend(
            page.items
                .into_iter()
                .filter(|entry| matches_log_stream(filter, entry.source)),
        );
        let Some(next) = page.next_cursor else {
            break page.retention;
        };
        if !seen.insert(next.clone()) {
            return Err(invalid("Retained log pagination made no progress.").into());
        }
        cursor = Some(next);
    };
    Ok(completed(
        json!({"run_id":run.record.id,"logs":entries,"retention":retention}),
    ))
}

pub(crate) fn cancel(
    args: &Args,
    client: &EnumerayClient,
    options: &Cancel,
) -> Result<Completion, Failure> {
    let workspace = Workspace::open(&location(args)?)?;
    let user = client.me()?.user_id;
    let run = workspace.select(client, user, options.run.as_deref())?;
    let id = run.remote_id()?.to_string();
    let receipt: Value = match client.request::<Value, Value>(
        reqwest::Method::PUT,
        &resource_path(&["runs", &id, "cancellation"])?,
        None,
        None,
    ) {
        Ok(receipt) => receipt,
        Err(error @ Error::Api { status: 409, .. }) => {
            if let Some(observed) = run.observe(client)?
                && is_terminal(&observed)
            {
                return Ok(completed(run.summary(Some(observed))));
            }
            return Err(error.into());
        }
        Err(error) => return Err(error.into()),
    };
    if receipt["run_id"] != id {
        return Err(invalid("Cancellation receipt belongs to a different run.").into());
    }
    if options.wait {
        return Ok(completed(run.summary(Some(wait(args, client, &run)?))));
    }
    Ok(completed(
        json!({"run_id":run.record.id,"path":run.path,"cancellation":receipt}),
    ))
}

pub(crate) fn collect(
    args: &Args,
    client: &EnumerayClient,
    options: &Collect,
) -> Result<Completion, Failure> {
    let workspace = Workspace::open(&location(args)?)?;
    let user = client.me()?.user_id;
    let mut run = workspace.select(client, user, options.run.as_deref())?;
    let output = options
        .output
        .as_ref()
        .map(|output| workspace.root.join(output));
    let _lock = run.writer()?;
    run.reload(client, user)?;
    outputs::collect(args, client, &mut run, options.wait, output.as_deref())
}

fn is_terminal(observed: &Value) -> bool {
    matches!(
        observed["state"].as_str(),
        Some("succeeded" | "failed" | "cancelled")
    )
}

fn wait(args: &Args, client: &EnumerayClient, run: &Run) -> Result<Value, Failure> {
    let id = run.remote_id()?.to_string();
    let result = observation::wait_run(args, client, id, 2, 24 * 60 * 60, false)?;
    let value = result
        .value
        .ok_or_else(|| invalid("Run observation returned no result."))?;
    run.validate_observation(&value)?;
    Ok(value)
}
