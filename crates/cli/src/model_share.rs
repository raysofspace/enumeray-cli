//! Own the author checkpoint and foreground lifetime of one locally shared model.

mod compact;
mod smoke;

use crate::{
    app::{Completion, Failure},
    args::{Args, Connector, ModelShare},
    commands, config, manifest,
    output::safe_text,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use enumeray_client::{EnumerayClient, Error, resource_path};
use enumeray_connector::{ShareServiceHandle, ShareServiceOptions, ShareSnapshot};
use enumeray_contracts::{
    execution::{
        ConnectionConfig, DriverConfig, ExecutionContextDefinition, ExecutionMode,
        InstallationDescriptor, ProcessCache, ProcessScratchPolicy, ScratchSymlinks,
    },
    management::{
        AccessMode, ConnectorEnrollmentFile, ContextMetadata, InvitationReceipt, ManagedModel,
        PublicationActivation, PublicationCreate, PublicationRegistration, ShareBootstrap,
        ShareInvitation, ShareInvitationReceipt, SharePublicationCreate, ShareRegistration,
        Visibility,
    },
    models::ParsedPublication,
    numeric::equivalent,
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const READINESS_LIMIT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const DISCLOSURE: &str = "This model runs on the author's computer under the author's regular OS account. The author can read files staged for the run. The submitter and model administrators can inspect retained inputs, outputs and logs through Enumeray.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    schema_version: u32,
    project: PathBuf,
    origin: String,
    user_id: Uuid,
    uid: u32,
    share_id: Uuid,
    bootstrap: ShareBootstrap,
    registration: Option<ShareRegistration>,
    current: Option<Release>,
    pending: Option<PendingRelease>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    superseded: Vec<Release>,
    invitations: Vec<SavedInvitation>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    id: String,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    python_path: Option<String>,
}

impl Release {
    fn matches(&self, snapshot: &ShareSnapshot, source: &ParsedPublication) -> bool {
        self.sha256 == snapshot.sha256
            && self.python_path.as_ref()
                == source.execution.environment.get("ENUMERAY_SHARE_PYTHON")
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingRelease {
    release: Release,
    expected_current: Option<String>,
    open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Recipient {
    Email(String),
    User(Uuid),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedInvitation {
    id: Uuid,
    recipient: Recipient,
    token: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    declined: bool,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

fn sha256(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn path_text(path: &Path) -> Result<&str, Error> {
    path.to_str()
        .ok_or_else(|| invalid("Sharing requires UTF-8 project and state paths."))
}

fn private_directory(path: &Path, uid: u32) -> Result<(), Error> {
    config::create_private_dir(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0 {
        return Err(invalid("Share state requires a private, owned directory."));
    }
    Ok(())
}

fn state_directory(project: &Path, uid: u32) -> Result<PathBuf, Error> {
    let base = env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .ok_or_else(|| invalid("Set XDG_STATE_HOME or HOME to a private state location."))?;
    if !base.is_absolute() {
        return Err(invalid("The share state location must be absolute."));
    }
    let root = base.join("enumeray/model-shares");
    let digest = sha256(path_text(project)?);
    // Check the existing prefix before creating directories. The entire tree
    // being shared must exclude credentials, work, and staged releases.
    let existing = root
        .ancestors()
        .find(|path| path.exists())
        .ok_or_else(|| invalid("Cannot locate the share state directory."))?;
    let projected = existing
        .canonicalize()?
        .join(root.strip_prefix(existing).expect("existing ancestor"));
    if projected.starts_with(project) {
        return Err(invalid(
            "Keep the share state directory outside the model project.",
        ));
    }
    private_directory(&root, uid)?;
    let directory = root.canonicalize()?.join(digest);
    private_directory(&directory, uid)?;
    Ok(directory)
}

fn os_account() -> Result<(u32, String), Error> {
    fn id(flag: &str) -> Result<String, Error> {
        let output = Command::new("/usr/bin/id").arg(flag).output()?;
        if !output.status.success() {
            return Err(invalid("Cannot identify the current OS account."));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }
    let uid = id("-u")?
        .parse::<u32>()
        .map_err(|_| invalid("Cannot identify the current OS account."))?;
    if uid == 0 {
        return Err(invalid("Run model share as your regular OS account."));
    }
    Ok((uid, id("-un")?))
}

fn ensure_launcher(path: &Path) -> Result<(), Error> {
    let executable = env::current_exe()?.canonicalize()?;
    match fs::read_link(path) {
        Ok(current) if current == executable => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // The context retains one launcher path across normal binary upgrades.
    let temp = path.with_file_name(format!("runner-{}.tmp", Uuid::new_v4()));
    symlink(executable, &temp)?;
    let result = fs::rename(&temp, path);
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result?;
    Ok(())
}

fn bootstrap(
    source: &ParsedPublication,
    root: &Path,
    private_share: bool,
) -> Result<ShareBootstrap, Error> {
    let definition = ExecutionContextDefinition {
        execution_mode: ExecutionMode::Development,
        driver: DriverConfig::Process {
            scratch: Some(ProcessScratchPolicy {
                max_bytes: 1_073_741_824,
                max_entries: 10_000,
                max_depth: 32,
                scan_interval_ms: 1_000,
                cache: ProcessCache::PerRun,
                symlinks: ScratchSymlinks::Forbid,
            }),
        },
        connection: ConnectionConfig::Direct {
            launcher: vec![path_text(&root.join("runner"))?.into()],
        },
        installation_roots: vec![path_text(&root.join("releases"))?.into()],
        work_root: path_text(&root.join("work"))?.into(),
        max_outstanding_assignments: 1,
        shared_workspace: None,
    };
    definition.validate_execution().map_err(invalid)?;
    Ok(ShareBootstrap {
        private_share: private_share.then_some(true),
        model: source.model.clone(),
        definition,
        metadata: ContextMetadata {
            location: "Author's computer".into(),
            disclosure: DISCLOSURE.into(),
        },
    })
}

fn save(root: &Path, state: &State) -> Result<(), Error> {
    config::write_private(&root.join("share.json"), state, true)
}

#[derive(clap::Args)]
pub(crate) struct ShareOptions {
    /// Project directory containing publication.json.
    #[arg(default_value = ".")]
    project: PathBuf,
    /// Set the display name for this share.
    #[arg(long)]
    name: Option<String>,
    /// Save a private invitation for the account with this verified email.
    #[arg(long, visible_alias = "with", conflicts_with = "invite_user")]
    invite_email: Option<String>,
    /// Save a private invitation for this Enumeray account UUID.
    #[arg(long)]
    invite_user: Option<Uuid>,
}

struct PublishOptions<'a> {
    project: &'a Path,
    open: bool,
    name: Option<&'a str>,
    invite_email: Option<&'a str>,
    invite_user: Option<Uuid>,
    simple: bool,
}

fn selected_recipient(options: &PublishOptions<'_>) -> Result<Option<Recipient>, Error> {
    if let Some(address) = options.invite_email {
        let address = address.trim().to_lowercase();
        if address.len() > 320 || !address.contains('@') || address.chars().any(char::is_control) {
            return Err(invalid("Supply a valid invitation email address."));
        }
        return Ok(Some(Recipient::Email(address)));
    }
    if options.invite_user.is_some_and(|user| user.is_nil()) {
        return Err(invalid("Supply a valid recipient account UUID."));
    }
    Ok(options.invite_user.map(Recipient::User))
}

fn policy_label(access: AccessMode, visibility: Visibility) -> String {
    let mode = match access {
        AccessMode::Invite => "invite-only",
        AccessMode::Open => "open",
        AccessMode::Request => "request approval",
    };
    format!("{mode}, {}", visibility.as_str())
}

fn confirm(
    state: &State,
    observed: Option<&ManagedModel>,
    account: &str,
    sha256: &str,
    open: bool,
    recipient: Option<&Recipient>,
) -> Result<bool, Error> {
    let (access, visibility) = if state.current.is_none() {
        if open {
            (AccessMode::Open, Visibility::Listed)
        } else {
            (AccessMode::Invite, Visibility::Unlisted)
        }
    } else {
        let model = observed.ok_or_else(|| invalid("Current share is unavailable."))?;
        (model.access_mode, model.visibility)
    };
    let mut output = io::stderr().lock();
    let model_id = state
        .registration
        .as_ref()
        .map_or(state.bootstrap.model.id.as_str(), |value| {
            value.model_id.as_str()
        });
    writeln!(
        output,
        "Share {} on {}",
        safe_text(model_id, false),
        safe_text(&state.origin, false)
    )?;
    writeln!(output, "Local release SHA-256: {sha256}")?;
    writeln!(output, "OS account: {}", safe_text(account, false))?;
    writeln!(output, "{DISCLOSURE}")?;
    writeln!(
        output,
        "Only share code you trust. The wrapper can access files and credentials available to your OS account."
    )?;
    writeln!(output, "Access: {}", policy_label(access, visibility))?;
    if let Some(recipient) = recipient {
        let address = match recipient {
            Recipient::Email(address) => address.clone(),
            Recipient::User(user) => user.to_string(),
        };
        writeln!(
            output,
            "Invitation recipient: {}",
            safe_text(&address, false)
        )?;
    }
    write!(output, "Activate this local share? [y/N] ")?;
    output.flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn model(client: &EnumerayClient, state: &State) -> Result<Option<ManagedModel>, Error> {
    let Some(registration) = &state.registration else {
        return Ok(None);
    };
    let model = client.management().managed_model(&registration.model_id)?;
    if model.owner_id != state.user_id
        || !model.can_manage
        || model.model_id != registration.model_id
    {
        return Err(invalid(
            "The saved model share is no longer owned by this account.",
        ));
    }
    Ok(Some(model))
}

fn reconcile_current(
    root: &Path,
    state: &mut State,
    model: Option<&ManagedModel>,
) -> Result<(), Error> {
    let observed = model.and_then(|value| value.current_publication_id.as_deref());
    if state
        .pending
        .as_ref()
        .is_some_and(|pending| Some(pending.release.id.as_str()) == observed)
    {
        state.current = state.pending.take().map(|pending| pending.release);
        save(root, state)?;
    }
    if state.current.as_ref().map(|release| release.id.as_str()) != observed {
        let position = state
            .superseded
            .iter()
            .position(|release| Some(release.id.as_str()) == observed);
        let Some(position) = position else {
            return Err(invalid(
                "The current publication changed outside this local share. Inspect the model on the selected service.",
            ));
        };
        state.current = Some(state.superseded.remove(position));
        save(root, state)?;
    }
    Ok(())
}

fn retain_invitation(state: &mut State, recipient: Option<&Recipient>) -> Result<(), Error> {
    if let Some(recipient) = recipient {
        if let Some(saved) = state
            .invitations
            .iter_mut()
            .find(|saved| &saved.recipient == recipient)
        {
            saved.declined = false;
            return Ok(());
        }
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| invalid("Cannot generate an invitation token."))?;
        state.invitations.push(SavedInvitation {
            id: Uuid::new_v4(),
            recipient: recipient.clone(),
            token: URL_SAFE_NO_PAD.encode(bytes),
            declined: false,
        });
    }
    Ok(())
}

fn register(
    client: &EnumerayClient,
    root: &Path,
    state: &mut State,
) -> Result<ShareRegistration, Error> {
    if state.registration.is_none() {
        let share_id = state.share_id.to_string();
        let reply: ShareRegistration = client.request(
            Method::PUT,
            &resource_path(&["model-shares", &share_id])?,
            Some(&state.bootstrap),
            None,
        )?;
        if reply.share_id != state.share_id
            || !enumeray_contracts::models::validation::valid_model_id(&reply.model_id)
            || reply.wrapper_model_id != state.bootstrap.model.id
            || reply.connector_id != format!("share-connector-{}", state.share_id.simple())
            || reply.context_id != format!("share-context-{}", state.share_id.simple())
            || reply.grant_id.is_nil()
        {
            return Err(invalid(
                "Service returned an inconsistent local share registration.",
            ));
        }
        state.registration = Some(reply);
        save(root, state)?;
    }
    Ok(state.registration.clone().expect("registered share"))
}

fn enroll(
    client: &EnumerayClient,
    root: &Path,
    registration: &ShareRegistration,
) -> Result<PathBuf, Error> {
    let credentials = root.join("credentials");
    let token = credentials.join("token");
    if token.try_exists()? {
        config::require_private(&token)?;
        return Ok(token);
    }
    let enrollment = root.join("enrollment.json");
    let document = enrollment_document(client, registration, &enrollment)?;
    if let Err(error) =
        enumeray_connector::enroll_share(client.base_url(), &credentials, &enrollment, false)
    {
        if !matches!(error, enumeray_connector::ShareEnrollmentError::Missing) {
            return Err(invalid(error.to_string()));
        }
        // Consumed documents accept an exact exchange even after expiry. A
        // definitive 404 permits another document for this same identity.
        let prior = root.join(format!("enrollment-{}.json", document.enrollment.id));
        fs::rename(&enrollment, prior)?;
        enrollment_document(client, registration, &enrollment)?;
        enumeray_connector::enroll_share(client.base_url(), &credentials, &enrollment, false)
            .map_err(|error| invalid(error.to_string()))?;
    }
    config::require_private(&token)?;
    Ok(token)
}

fn enrollment_document(
    client: &EnumerayClient,
    registration: &ShareRegistration,
    path: &Path,
) -> Result<ConnectorEnrollmentFile, Error> {
    if !path.try_exists()? {
        commands::connector(
            client,
            &Connector::Enrollment {
                id: registration.connector_id.clone(),
                output: path.to_path_buf(),
            },
            true,
        )?;
    }
    config::require_private(path)?;
    let document: ConnectorEnrollmentFile = config::read_json(path)?;
    if !commands::valid_enrollment(&document.enrollment, &registration.connector_id)
        || document.api_base_url.as_deref() != Some(client.base_url().trim_end_matches('/'))
    {
        return Err(invalid(
            "The retained enrollment does not match this share.",
        ));
    }
    Ok(document)
}

fn check_running(service: &ShareServiceHandle, until: Option<Instant>) -> Result<(), Failure> {
    if service.is_stopping() {
        return Err(Failure {
            error: invalid("Share interrupted. Rerun the same command to resume."),
            exit: 130,
        });
    }
    if service.is_finished() {
        return Err(invalid("The foreground connector stopped before the share was ready.").into());
    }
    if until.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(Failure {
            error: invalid(
                "The local share did not become ready in time. Rerun the same command to resume.",
            ),
            exit: 5,
        });
    }
    Ok(())
}

struct ActivationContext<'a> {
    args: &'a Args,
    root: &'a Path,
    service: &'a ShareServiceHandle,
    simple: bool,
}

fn activate(
    client: &EnumerayClient,
    registration: &ShareRegistration,
    pending: &PendingRelease,
    staged: StagedShare,
    context: ActivationContext<'_>,
    until: Instant,
) -> Result<(), Failure> {
    let StagedShare {
        mut source,
        snapshot,
        smoke_test,
    } = staged;
    let service = context.service;
    source.execution.context_id = Some(registration.context_id.clone());
    source.execution.release_path = Some(path_text(&snapshot.path)?.into());
    source.execution.snapshot_sha256 = Some(snapshot.sha256.clone());
    let candidate = source
        .candidate(&pending.release.id)
        .map_err(|error| invalid(error.to_string()))?;
    let model = registration.model_id.as_str();
    let id = candidate.id.as_str();
    check_running(service, Some(until))?;
    let reply: PublicationRegistration = if context.simple {
        client.request(
            Method::PUT,
            &resource_path(&[
                "model-shares",
                &registration.share_id.to_string(),
                "publications",
                id,
            ])?,
            Some(&SharePublicationCreate {
                definition: candidate.definition.clone(),
                descriptor: candidate.descriptor.clone(),
            }),
            None,
        )?
    } else {
        client.request(
            Method::POST,
            &resource_path(&["models", model, "publications"])?,
            Some(&candidate),
            None,
        )?
    };
    if reply.id != id
        || !matches!(
            reply.status.as_str(),
            "validating" | "ready" | "failed" | "published"
        )
    {
        return Err(
            invalid("Service returned an inconsistent share publication registration.").into(),
        );
    }
    loop {
        check_running(service, Some(until))?;
        let publication = client.management().publication(model, id)?;
        verify_candidate(registration, &candidate, &publication)?;
        match publication.status.as_str() {
            "ready" if service.is_online() => {
                if publication
                    .validation_evidence
                    .as_ref()
                    .and_then(|evidence| evidence.verified_digests.get("."))
                    != Some(&snapshot.sha256)
                {
                    return Err(
                        invalid("Connector validation omitted the staged release digest.").into(),
                    );
                }
                break;
            }
            "ready" | "validating" => thread::sleep(POLL_INTERVAL),
            "failed" => {
                let message = publication.validation_message.as_deref().map_or_else(
                    || "Check the connector diagnostics, then share a corrected version.".into(),
                    |message| safe_text(message, false),
                );
                return Err(invalid(format!(
                    "Connector validation failed for the staged release. {message}"
                ))
                .into());
            }
            _ => {
                return Err(
                    invalid("The selected share publication is in an unexpected state.").into(),
                );
            }
        }
    }
    check_running(service, Some(until))?;
    if let Some(smoke_test) = smoke_test {
        smoke::verify(
            context.args,
            client,
            &candidate,
            model,
            &snapshot.path.join(smoke_test),
            context.root,
            || check_running(service, Some(until)),
        )?;
    }
    check_running(service, Some(until))?;
    let request = PublicationActivation {
        publication_delegation_id: None,
        expected_current_publication_id: pending.expected_current.clone(),
        share_open_access: (!context.simple && pending.open).then_some(true),
        share_display_name: pending.display_name.clone(),
        share_expected_generation: None,
    };
    let receipt = client
        .management()
        .activate_publication(model, id, &request)?;
    if receipt.id != id || receipt.status != "published" {
        return Err(invalid("Service returned an inconsistent share activation receipt.").into());
    }
    Ok(())
}

fn verify_candidate(
    registration: &ShareRegistration,
    candidate: &PublicationCreate,
    publication: &enumeray_contracts::management::PublicationDetail,
) -> Result<(), Error> {
    let descriptor: InstallationDescriptor =
        serde_json::from_value(publication.descriptor.clone())?;
    if publication.model_id != registration.model_id
        || publication.id != candidate.id
        || publication.context_id != registration.context_id
        || publication.grant_id != registration.grant_id
        || descriptor.wrapper_model_id.as_deref() != Some(&registration.wrapper_model_id)
        || !equivalent(
            &serde_json::to_value(descriptor.spec())?,
            &serde_json::to_value(&candidate.descriptor)?,
        )
        || !equivalent(
            &publication.definition,
            &serde_json::to_value(&candidate.definition)?,
        )
    {
        return Err(invalid(
            "Service publication differs from the staged local release.",
        ));
    }
    Ok(())
}

fn invitation_file(
    client: &EnumerayClient,
    root: &Path,
    share: &str,
    uid: u32,
    model: &str,
    saved: &SavedInvitation,
    simple: bool,
) -> Result<PathBuf, Error> {
    let id = saved.id.to_string();
    let directory = root.join("invitations");
    private_directory(&directory, uid)?;
    let path = directory.join(format!("{id}.json"));
    if path.try_exists()? {
        config::require_private(&path)?;
        let mut document: serde_json::Value = config::read_json(&path)?;
        let origin = document
            .as_object_mut()
            .and_then(|object| object.remove("api_url"));
        let receipt: InvitationReceipt = serde_json::from_value(document)?;
        if receipt.id != saved.id
            || receipt.model_id != model
            || receipt.token != saved.token
            || origin
                .as_ref()
                .is_some_and(|origin| origin != client.base_url())
        {
            return Err(invalid(
                "The private invitation file differs from the saved share invitation.",
            ));
        }
        if simple && origin.is_none() {
            write_invitation(&path, &receipt, Some(client.base_url()), true)?;
        }
        return Ok(path);
    }
    let (recipient_id, recipient_email) = match &saved.recipient {
        Recipient::Email(address) => (None, Some(address.clone())),
        Recipient::User(user) => (Some(*user), None),
    };
    let receipt: ShareInvitationReceipt = client.request(
        Method::PUT,
        &resource_path(&["model-shares", share, "invitations", &id])?,
        Some(&ShareInvitation {
            recipient_id,
            recipient_email,
            token_sha256: sha256(&saved.token),
        }),
        None,
    )?;
    if receipt.id != saved.id || receipt.model_id != model {
        return Err(invalid(
            "Service returned an inconsistent share invitation receipt.",
        ));
    }
    write_invitation(
        &path,
        &InvitationReceipt {
            id: saved.id,
            model_id: model.into(),
            token: saved.token.clone(),
            expires_at: receipt.expires_at,
        },
        simple.then(|| client.base_url()),
        false,
    )?;
    Ok(path)
}

fn write_invitation(
    path: &Path,
    receipt: &InvitationReceipt,
    origin: Option<&str>,
    replace: bool,
) -> Result<(), Error> {
    let mut document = serde_json::to_value(receipt)?;
    if let Some(origin) = origin {
        document["api_url"] = json!(origin);
    }
    config::write_private(path, &document, replace)
}

fn invitations(
    client: &EnumerayClient,
    root: &Path,
    state: &mut State,
    model: &str,
    simple: bool,
) -> Vec<PathBuf> {
    let share = state.share_id.to_string();
    let mut paths = Vec::new();
    let mut changed = false;
    for saved in state.invitations.iter_mut().filter(|saved| !saved.declined) {
        match invitation_file(client, root, &share, state.uid, model, saved, simple) {
            Ok(path) => paths.push(path),
            Err(error) => {
                saved.declined = matches!(
                    error,
                    Error::Api {
                        status: 400 | 404 | 409 | 422,
                        ..
                    }
                );
                changed |= saved.declined;
                eprintln!(
                    "Invitation could not be saved. {}",
                    safe_text(&error.to_string(), false)
                );
                if saved.declined {
                    eprintln!(
                        "Check the recipient and use an invitation option the next time you start the share."
                    );
                } else {
                    eprintln!("The invitation will be retried when you restart this share.");
                }
            }
        }
    }
    if changed && let Err(error) = save(root, state) {
        eprintln!(
            "Invitation progress could not be saved. {}",
            safe_text(&error.to_string(), false)
        );
    }
    paths
}

struct StagedShare {
    source: ParsedPublication,
    snapshot: ShareSnapshot,
    smoke_test: Option<String>,
}

fn serve(
    client: &EnumerayClient,
    root: &Path,
    state: &mut State,
    staged: StagedShare,
    service: &ShareServiceHandle,
    args: &Args,
    options: &PublishOptions<'_>,
) -> Result<(), Failure> {
    let until = Instant::now() + READINESS_LIMIT;
    let client = client.with_deadline(until);
    let registration = state.registration.as_ref().expect("registered share");
    if let Some(pending) = &state.pending
        && pending.release.matches(&staged.snapshot, &staged.source)
    {
        activate(
            &client,
            registration,
            pending,
            staged,
            ActivationContext {
                args,
                root,
                service,
                simple: options.simple,
            },
            until,
        )?;
        state.current = state.pending.take().map(|pending| pending.release);
        save(root, state)?;
    }
    let model = loop {
        check_running(service, Some(until))?;
        let model = model(&client, state)?.expect("registered share");
        if options.simple {
            require_private_policy(&model)?;
        }
        if model.current_publication_id.as_deref()
            != state.current.as_ref().map(|current| current.id.as_str())
        {
            return Err(invalid("The share's current publication changed during startup.").into());
        }
        let online = model
            .current_publication
            .as_ref()
            .and_then(|publication| publication.submission_availability.share_online);
        match online {
            Some(true) if service.is_online() => break model,
            Some(_) => thread::sleep(POLL_INTERVAL),
            None => {
                return Err(invalid(
                    "The selected service did not report local share availability.",
                )
                .into());
            }
        }
    };
    if let Some(name) = options.name
        && name != model.name
    {
        rename(&client, &model, name)?;
    }
    let invitations = invitations(&client, root, state, &model.model_id, options.simple);
    check_running(service, None)?;
    let mut output = io::stdout().lock();
    if args.json {
        writeln!(
            output,
            "{}",
            json!({
                "event": "share_online",
                "share": model.model_id,
                "model_id": model.model_id,
                "publication_id": model.current_publication_id,
                "api_url": client.base_url(),
                "online": true,
                "access": model.access_mode,
                "visibility": model.visibility,
                "invitation_files": invitations,
            })
        )?;
        output.flush()?;
        return Ok(());
    }
    writeln!(output, "Model ID: {}", safe_text(&model.model_id, false))?;
    writeln!(output, "Online: yes")?;
    writeln!(
        output,
        "Access: {}",
        policy_label(model.access_mode, model.visibility)
    )?;
    for path in invitations {
        writeln!(
            output,
            "Invitation file: {}",
            safe_text(path_text(&path)?, false)
        )?;
    }
    writeln!(output, "Press Ctrl+C to stop accepting new runs.")?;
    output.flush()?;
    Ok(())
}

fn require_private_policy(model: &ManagedModel) -> Result<(), Error> {
    if model.access_mode != AccessMode::Invite || model.visibility != Visibility::Unlisted {
        return Err(invalid(
            "This private share has an unexpected access policy. Inspect its policy before reopening admission.",
        ));
    }
    Ok(())
}

fn rename(client: &EnumerayClient, model: &ManagedModel, name: &str) -> Result<(), Error> {
    let publication = model
        .current_publication_id
        .as_deref()
        .ok_or_else(|| invalid("The selected share has no current publication."))?;
    let receipt = client.management().activate_publication(
        &model.model_id,
        publication,
        &PublicationActivation {
            publication_delegation_id: None,
            expected_current_publication_id: Some(publication.into()),
            share_open_access: None,
            share_display_name: Some(name.into()),
            share_expected_generation: Some(model.generation),
        },
    )?;
    if receipt.id != publication || receipt.status != "published" {
        return Err(invalid(
            "Service returned an inconsistent share rename receipt.",
        ));
    }
    Ok(())
}

fn stage_project(
    project: &Path,
    releases: &Path,
    model_id: Option<&str>,
    options: &PublishOptions<'_>,
) -> Result<StagedShare, Error> {
    if options.simple {
        let (original, document) = compact::read_document(&project.join("publication.json"))?;
        if document.get("schema_version").is_some() {
            let manifest = compact::Compact::parse(document)?;
            let snapshot =
                enumeray_connector::stage_share_sources(project, releases, &manifest.sources()?)
                    .map_err(invalid)?;
            let path = snapshot.path.join("publication.json");
            if compact::read_document(&path)?.0 != original {
                return Err(invalid(
                    "publication.json changed while sharing. Repeat with the intended inputs.",
                ));
            }
            manifest.check_installation(&snapshot.path)?;
            let smoke_test = manifest.smoke_test().map(str::to_owned);
            let mut source = manifest.normalize(
                model_id
                    .map(str::to_owned)
                    .unwrap_or_else(|| compact::project_id(project)),
                options.name,
            )?;
            if source.definition.input_schema["x-enumeray-file-workspace"]
                .get("python")
                .is_some()
                && let Some(path) = env::var_os("ENUMERAY_SHARE_PYTHON")
            {
                let path = PathBuf::from(path);
                if !path.is_absolute() {
                    return Err(invalid(
                        "ENUMERAY_SHARE_PYTHON must be an absolute interpreter path.",
                    ));
                }
                source
                    .execution
                    .environment
                    .insert("ENUMERAY_SHARE_PYTHON".into(), path_text(&path)?.into());
            }
            source
                .validate()
                .map_err(|error| invalid(error.to_string()))?;
            return Ok(StagedShare {
                source,
                snapshot,
                smoke_test,
            });
        }
    }
    let snapshot = enumeray_connector::stage_share_snapshot(project, releases).map_err(invalid)?;
    let (_, mut source) = manifest::publication_source(&snapshot.path.join("publication.json"))?;
    if let Some(name) = options.name {
        source.model.name = name.into();
        source
            .validate()
            .map_err(|error| invalid(error.to_string()))?;
    }
    if source.execution.slurm_script.is_some() || source.execution.snapshot_sha256.is_some() {
        return Err(invalid(
            "Model share requires a process declaration without a Slurm script or a custom snapshot digest.",
        ));
    }
    let entrypoint = snapshot.path.join(&source.execution.entrypoint[0]);
    let metadata = fs::symlink_metadata(entrypoint)
        .map_err(|_| invalid("The project entrypoint is missing from the staged release."))?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(invalid(
            "The staged project entrypoint must be a regular executable file.",
        ));
    }
    Ok(StagedShare {
        source,
        snapshot,
        smoke_test: None,
    })
}

pub(crate) fn execute(args: &Args, options: &ModelShare) -> Result<Completion, Failure> {
    if args.json || !io::stdin().is_terminal() {
        return Err(invalid("Run model share in an interactive terminal.").into());
    }
    execute_share(
        args,
        &PublishOptions {
            project: &options.project,
            open: options.open,
            name: None,
            invite_email: options.invite_email.as_deref(),
            invite_user: options.invite_user,
            simple: false,
        },
    )
}

pub(crate) fn execute_simple(args: &Args, options: &ShareOptions) -> Result<Completion, Failure> {
    execute_share(
        args,
        &PublishOptions {
            project: &options.project,
            open: false,
            name: options.name.as_deref(),
            invite_email: options.invite_email.as_deref(),
            invite_user: options.invite_user,
            simple: true,
        },
    )
}

fn project_directory(directory: Option<&Path>, project: &Path) -> Result<PathBuf, Error> {
    let project = if let Some(directory) = directory {
        let directory = directory
            .canonicalize()
            .map_err(|_| invalid("The -C directory must already exist."))?;
        if !directory.is_dir() {
            return Err(invalid("The -C path must be a directory."));
        }
        directory.join(project).canonicalize()?
    } else {
        project.canonicalize()?
    };
    if !project.is_dir() {
        return Err(invalid("The share project must be a directory."));
    }
    Ok(project)
}

fn execute_share(args: &Args, options: &PublishOptions<'_>) -> Result<Completion, Failure> {
    let recipient = selected_recipient(options)?;
    let (uid, account) = os_account()?;
    let project = project_directory(args.directory.as_deref(), options.project)?;
    let profile = args
        .config
        .clone()
        .map(Ok)
        .unwrap_or_else(config::default_path)?;
    let client = config::client(args, &config::load(&profile)?)?;
    let user_id = client.me()?.user_id;
    let root = state_directory(&project, uid)?;
    let _lock = config::lock_private(
        &root.join("share"),
        "This model share is already running in another terminal.",
    )?;
    let releases = root.join("releases");
    private_directory(&releases, uid)?;
    let saved = root.join("share.json");
    let existing: Option<State> = if saved.try_exists()? {
        config::require_private(&saved)?;
        let state: State = config::read_json(&saved)?;
        if state.schema_version != 1
            || state.project != project
            || state.origin != client.base_url()
            || state.user_id != user_id
            || state.uid != uid
        {
            return Err(invalid("This project already has a share bound to another service or account. Restore its original settings to resume.").into());
        }
        if options.simple && state.bootstrap.private_share != Some(true) {
            return Err(invalid(
                "This project has a legacy share. To publish a private share, use a separate project directory.",
            )
            .into());
        }
        Some(state)
    } else {
        None
    };
    let staged = stage_project(
        &project,
        &releases,
        existing
            .as_ref()
            .map(|state| state.bootstrap.model.id.as_str()),
        options,
    )?;
    let StagedShare {
        source, snapshot, ..
    } = &staged;
    let mut state = if let Some(state) = existing {
        if state.bootstrap.model.id != source.model.id {
            return Err(invalid(
                "The project's declared model ID changed. Restore it to resume the share.",
            )
            .into());
        }
        state
    } else {
        State {
            schema_version: 1,
            project,
            origin: client.base_url().into(),
            user_id,
            uid,
            share_id: Uuid::new_v4(),
            bootstrap: bootstrap(source, &root, options.simple)?,
            registration: None,
            current: None,
            pending: None,
            superseded: Vec::new(),
            invitations: Vec::new(),
        }
    };
    let observed = model(&client, &state)?;
    reconcile_current(&root, &mut state, observed.as_ref())?;
    if options.simple
        && let Some(model) = observed.as_ref()
    {
        require_private_policy(model)?;
    }
    if state.current.is_some()
        && options.open
        && observed
            .as_ref()
            .is_none_or(|model| model.access_mode != AccessMode::Open)
    {
        return Err(invalid("The saved share is invite-only. Use the model access policy to open an already activated share.").into());
    }
    let restart = state
        .current
        .as_ref()
        .is_some_and(|release| release.matches(snapshot, source));
    let approved = state.pending.as_ref().is_some_and(|pending| {
        pending.release.matches(snapshot, source)
            && (!options.simple || !pending.open)
            && pending.expected_current.as_ref()
                == state.current.as_ref().map(|release| &release.id)
            && (!options.open || pending.open || state.current.is_some())
    });
    if !restart && !approved {
        let initial_open = state.current.is_none() && options.open;
        if options.simple {
            eprintln!("{DISCLOSURE}");
        } else if !confirm(
            &state,
            observed.as_ref(),
            &account,
            &snapshot.sha256,
            initial_open,
            recipient.as_ref(),
        )? {
            return Ok(Completion {
                value: None,
                exit: 0,
            });
        }
        if let Some(previous) = state.pending.take() {
            state.superseded.push(previous.release);
        }
        state.pending = Some(PendingRelease {
            release: Release {
                id: format!("pub-{}", Uuid::new_v4()),
                sha256: snapshot.sha256.clone(),
                python_path: source
                    .execution
                    .environment
                    .get("ENUMERAY_SHARE_PYTHON")
                    .cloned(),
            },
            expected_current: state.current.as_ref().map(|release| release.id.clone()),
            open: initial_open,
            display_name: options.simple.then(|| source.model.name.clone()),
        });
    }
    retain_invitation(&mut state, recipient.as_ref())?;
    save(&root, &state)?;
    ensure_launcher(&root.join("runner"))?;
    let registration = register(&client, &root, &mut state)?;
    let token = enroll(&client, &root, &registration)?;
    for name in ["journal", "work"] {
        private_directory(&root.join(name), uid)?;
    }
    let service = enumeray_connector::start_share_service(ShareServiceOptions {
        journal: root.join("journal"),
        api_base_url: client.base_url().into(),
        connector_id: registration.connector_id,
        token_file: token,
        allow_insecure_http: false,
    })
    .map_err(invalid)?;
    let result = serve(&client, &root, &mut state, staged, &service, args, options);
    let stopped_during_startup = result.is_err() && service.is_finished();
    if result.is_err() {
        service.request_stop();
    }
    let shutdown = service.wait();
    if stopped_during_startup && let Err(error) = &shutdown {
        return Err(invalid(format!(
            "The foreground connector stopped before the share was ready. {}",
            safe_text(error, false)
        ))
        .into());
    }
    result?;
    shutdown.map_err(invalid)?;
    if args.json {
        let registration = state.registration.as_ref().expect("registered share");
        let mut output = io::stdout().lock();
        writeln!(
            output,
            "{}",
            json!({
                "event": "share_offline",
                "share": registration.model_id,
                "model_id": registration.model_id,
                "online": false,
            })
        )?;
        output.flush()?;
    }
    Ok(Completion {
        value: None,
        exit: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_resolves_projects_from_the_selected_directory() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("workspace");
        let project = base.join("project");
        fs::create_dir_all(&project).unwrap();

        assert_eq!(
            project_directory(Some(&project), Path::new(".")).unwrap(),
            project.canonicalize().unwrap()
        );
        assert_eq!(
            project_directory(Some(&base), Path::new("project")).unwrap(),
            project.canonicalize().unwrap()
        );
        assert_eq!(
            project_directory(Some(&project), &base).unwrap(),
            base.canonicalize().unwrap()
        );
        assert!(project_directory(Some(&base.join("missing")), &project).is_err());
    }
}
