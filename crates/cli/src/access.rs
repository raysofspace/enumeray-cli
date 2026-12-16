use crate::local::{self, Dir, required_id, required_number, required_string};
use crate::net::{self, Session};
use crate::{Error, Output, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Method;
use rustix::fs;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use std::thread;
use std::time::Duration;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const INVITATION_LIMIT: usize = 4096;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

pub fn mailbox(value: &str) -> Result<String> {
    let invalid = || Error::invalid("Expected one ASCII email address");
    let value = value.trim_matches([' ', '\t']);
    let (local, domain) = value.split_once('@').ok_or_else(invalid)?;
    if value.len() > 254
        || local.len() > 64
        || local.split('.').any(|part| {
            part.is_empty()
                || !part.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&byte)
                })
        })
        || domain.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err(invalid());
    }
    Ok(value.to_ascii_lowercase())
}

pub fn shares(session: &Session) -> Result<Value> {
    let mut items = pages(session, "/shares", "share")?;
    for item in &items {
        summary(item)?;
    }
    items.sort_by(|first, second| {
        first["name"]
            .as_str()
            .cmp(&second["name"].as_str())
            .then_with(|| first["share"].as_str().cmp(&second["share"].as_str()))
    });
    Ok(json!({"shares": items}))
}

pub fn describe(session: &Session, share: &str) -> Result<Value> {
    let path = format!("/shares/{share}");
    let description = crate::transfer::Retry::default()
        .run(|| session.request(Method::GET, &path).transfer_json(&[200]))?;
    validate_description(share, description)
}

pub(crate) fn describe_interruptible(
    session: &Session,
    share: &str,
    stopped: &Arc<AtomicBool>,
) -> Result<Value> {
    let path = format!("/shares/{share}");
    let description = crate::transfer::Retry::interruptible(stopped).run(|| {
        session
            .request(Method::GET, &path)
            .interruptible(stopped)
            .transfer_json(&[200])
    })?;
    validate_description(share, description)
}

fn validate_description(share: &str, description: Value) -> Result<Value> {
    summary(&description)?;
    required_id(&description, "version_id")?;
    required_number(&description, "max_input_bytes")?;
    required_number(&description, "max_output_bytes")?;
    required_string(&description, "description")?;
    if description["share"] != share {
        return Err(Error::local(
            "The returned description differs from the requested share",
        ));
    }
    Ok(description)
}

fn summary(item: &Value) -> Result<()> {
    crate::publication::label(required_string(item, "name")?)?;
    required_id(&item["publisher"], "user_id")?;
    let email = required_string(&item["publisher"], "email")?;
    if mailbox(email)? != email {
        return Err(Error::local(
            "The service returned a noncanonical publisher address",
        ));
    }
    if !required_string(item, "share").is_ok_and(local::share_ref) || !item["online"].is_boolean() {
        return Err(Error::local("The service returned invalid share metadata"));
    }
    Ok(())
}

pub fn list(session: &Session, share: &str) -> Result<Value> {
    let items = pages(session, &format!("/shares/{share}/access"), "email")?;
    for item in &items {
        let email = required_string(item, "email")?;
        let state = required_string(item, "state")?;
        access_response(item, email, state)?;
        if !matches!(state, "invited" | "granted") {
            return Err(Error::local(
                "The service returned an invalid access listing",
            ));
        }
    }
    Ok(json!({"share": share, "items": items}))
}

fn pages(session: &Session, path: &str, identity: &str) -> Result<Vec<Value>> {
    'snapshot: for attempt in 0..3 {
        let mut items = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut next = path.to_owned();
        loop {
            let page = match session.request(Method::GET, &next).json(&[200]) {
                Err(error) if error.code == "cursor_expired" && attempt < 2 => continue 'snapshot,
                result => result?,
            };
            let page_items = page["items"]
                .as_array()
                .filter(|items| items.len() <= 100)
                .ok_or_else(|| Error::local("The service returned an invalid list page"))?;
            for item in page_items {
                items.insert(required_string(item, identity)?.to_owned(), item.clone());
            }
            match page.get("next_cursor") {
                Some(Value::Null) => return Ok(items.into_values().collect()),
                Some(Value::String(cursor)) if seen.insert(cursor.clone()) => {
                    next = net::with_cursor(path, cursor)?;
                }
                _ => {
                    return Err(Error::local(
                        "The service returned an invalid list continuation",
                    ));
                }
            }
        }
    }
    unreachable!("The last listing attempt returns the cursor error")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invitation {
    schema_version: u32,
    service: String,
    share: String,
    email: String,
    token: String,
    expires_at: String,
}

impl Invitation {
    fn parse(value: Value) -> Result<Self> {
        let file: Self = serde_json::from_value(value)
            .map_err(|_| Error::local("The invitation file has an invalid format"))?;
        if file.schema_version != 1
            || !local::share_ref(&file.share)
            || !mailbox(&file.email).is_ok_and(|normalized| normalized == file.email)
            || file.token.len() != 43
            || !URL_SAFE_NO_PAD
                .decode(&file.token)
                .is_ok_and(|bytes| bytes.len() == 32)
        {
            return Err(Error::local("The invitation file has an invalid format"));
        }
        timestamp(&file.expires_at)?;
        Ok(file)
    }
}

fn timestamp(value: &str) -> Result<OffsetDateTime> {
    if !value.ends_with('Z') {
        return Err(Error::local("Expected a UTC invitation expiry"));
    }
    OffsetDateTime::parse(value, &Rfc3339).map_err(|_| Error::local("Invalid invitation expiry"))
}

fn private_directory(directory: &Dir) -> Result<()> {
    let stat = directory.identity()?;
    if stat.st_mode & 0o7777 != 0o700 || stat.st_uid != rustix::process::geteuid().as_raw() {
        return Err(Error::local(
            "The invitation state requires owner-only directories (0700)",
        ));
    }
    Ok(())
}

fn safe_invitation_root(directory: &Dir) -> Result<()> {
    let insecure = || {
        Error::local(
            "The invitation root or one of its parent directories is writable by other users or has an untrusted owner",
        )
    };
    let owner = rustix::process::geteuid().as_raw();
    let selected = directory.identity()?;
    if selected.st_uid != owner || selected.st_mode & 0o022 != 0 {
        return Err(insecure());
    }
    let mut current = Dir::open(Path::new("/"), false)?;
    for component in directory.path.components().skip(1) {
        let ancestor = current.identity()?;
        let trusted_owner = ancestor.st_uid == owner || ancestor.st_uid == 0;
        let protected_entries = ancestor.st_mode & 0o022 == 0 || ancestor.st_mode & 0o1000 != 0;
        if !trusted_owner || !protected_entries {
            return Err(insecure());
        }
        current = current.child(component.as_os_str())?;
    }
    let visible = current.identity()?;
    if visible.st_ino != selected.st_ino || visible.st_dev != selected.st_dev {
        return Err(Error::local(
            "The invitation root changed while it was open",
        ));
    }
    Ok(())
}

fn check_invitation_directory(root: &Dir, meta: &Dir, invitations: &Dir) -> Result<()> {
    safe_invitation_root(root)?;
    if !meta.is_bound_to(root, ".enumeray")? || !invitations.is_bound_to(meta, "invitations")? {
        return Err(Error::local(
            "The invitation directory changed while it was open",
        ));
    }
    private_directory(meta)?;
    private_directory(invitations)
}

#[derive(Clone, Copy)]
enum InvitationFile {
    RecipientCopy,
    OwnerFile,
}

fn read_private_file(directory: &Dir, name: &str, kind: InvitationFile) -> Result<Vec<u8>> {
    let file = directory
        .file(name)
        .map_err(|_| Error::local("Expected a private regular invitation file with one link"))?;
    let private = |stat: &fs::Stat| {
        local::regular(stat)
            && stat.st_uid == rustix::process::geteuid().as_raw()
            && match kind {
                InvitationFile::RecipientCopy => stat.st_mode & 0o077 == 0,
                InvitationFile::OwnerFile => stat.st_mode & 0o7777 == 0o600,
            }
    };
    let before =
        fs::fstat(&file).map_err(|_| Error::local("Could not check the invitation file"))?;
    if !private(&before) {
        return Err(Error::local(match kind {
            InvitationFile::RecipientCopy => {
                "The invitation copy must be accessible only to its owner"
            }
            InvitationFile::OwnerFile => {
                "The invitation file must be owned by this user with mode 0600"
            }
        }));
    }
    let mut bytes = Vec::new();
    (&file)
        .take(INVITATION_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    let after =
        fs::fstat(&file).map_err(|_| Error::local("Could not check the invitation file"))?;
    if bytes.len() > INVITATION_LIMIT || !private(&after) || !local::same_file(&before, &after) {
        return Err(Error::local(
            "The invitation file changed or exceeds its size limit",
        ));
    }
    Ok(bytes)
}

pub fn invite(session: &Session, directory: &Dir, share: &str, email: &str) -> Result<Value> {
    invite_interruptible(session, directory, share, email, None)
}

pub(crate) fn invite_interruptible(
    session: &Session,
    directory: &Dir,
    share: &str,
    email: &str,
    stopped: Option<&Arc<AtomicBool>>,
) -> Result<Value> {
    safe_invitation_root(directory)?;
    let target = directory
        .path
        .to_str()
        .ok_or_else(|| Error::invalid("The invitation path must use UTF-8"))?;
    let meta = directory.ensure(".enumeray")?;
    private_directory(&meta)?;
    let invitations = meta.ensure("invitations")?;
    private_directory(&invitations)?;
    if let Some(stopped) = stopped {
        session.verify_interruptible(stopped)?;
    } else {
        session.verify()?;
    }
    let operation = Operation::begin(session, "invite", share, email, target)?;
    check_invitation_directory(directory, &meta, &invitations)?;
    let reply = operation.post_interruptible(
        session,
        &format!("/shares/{share}/invitations"),
        &json!({"email": email}),
        201,
        stopped,
    )?;
    let invitation = Invitation::parse(reply.clone())?;
    if invitation.service != session.transport.origin
        || invitation.share != share
        || invitation.email != email
        || timestamp(&invitation.expires_at)? <= OffsetDateTime::now_utc()
    {
        return Err(Error::local(
            "The response differs from the requested invitation",
        ));
    }
    check_invitation_directory(directory, &meta, &invitations)?;
    let name = format!("{}.json", operation.key);
    let bytes = local::canonical(&reply)?;
    if invitations.stat(&name)?.is_none() {
        invitations.write_private_file(&name, &bytes)?;
    }
    if read_private_file(&invitations, &name, InvitationFile::OwnerFile)? != bytes {
        return Err(Error::local(
            "The invitation path already contains different bytes",
        ));
    }
    invitations.sync()?;
    check_invitation_directory(directory, &meta, &invitations)?;
    operation.finish()?;
    Ok(
        json!({"share": share, "path": invitations.path.join(name), "expires_at": invitation.expires_at}),
    )
}

pub fn accept(
    session: &Session,
    root: &Dir,
    path: &Path,
    expected_share: Option<&str>,
) -> Result<Value> {
    let path = local::resolve(&root.path, path);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::invalid("Expected a UTF-8 invitation file path"))?;
    let parent = Dir::open(
        path.parent()
            .ok_or_else(|| Error::invalid("Expected an invitation file"))?,
        false,
    )
    .map_err(|_| Error::local("Could not open the invitation's parent without following links"))?;
    let bytes = read_private_file(&parent, name, InvitationFile::RecipientCopy)?;
    let decoded = local::decode(&bytes)
        .map_err(|_| Error::local("The invitation file has an invalid format"))?;
    let invitation = Invitation::parse(decoded)?;
    if invitation.service != session.transport.origin {
        return Err(Error::local(
            "The invitation belongs to another service origin",
        ));
    }
    if expected_share.is_some_and(|share| share != invitation.share) {
        return Err(Error::local(
            "The invitation does not match the selected share",
        ));
    }
    let account = session.request(Method::GET, "/me").json(&[200])?;
    let verified_email = required_string(&account, "email")?;
    if required_id(&account, "user_id")? != session.user_id {
        return Err(Error::local(
            "The verified account differs from the active session",
        ));
    }
    let share = invitation.share.as_str();
    if timestamp(&invitation.expires_at)? <= OffsetDateTime::now_utc() {
        // Authorization follows the verified account ID, including after an address change.
        describe(session, share)?;
    } else {
        if mailbox(verified_email)? != invitation.email {
            return Err(Error::local(
                "The invitation is addressed to another verified account",
            ));
        }
        let fingerprint = local::hash(invitation.token.as_bytes());
        let operation = Operation::begin(session, "redeem", share, &fingerprint, "")?;
        let reply = operation.post(
            session,
            &format!("/shares/{share}/redeem"),
            &json!({"token": invitation.token}),
            200,
        )?;
        access_response(&reply, &invitation.email, "granted")?;
        operation.finish()?;
    }
    Ok(json!({"share": share, "email": invitation.email}))
}

pub fn revoke(session: &Session, share: &str, email: &str) -> Result<Value> {
    session.verify()?;
    let operation = Operation::begin(session, "revoke", share, email, "")?;
    let reply = operation.post(
        session,
        &format!("/shares/{share}/revoke"),
        &json!({"email": email}),
        200,
    )?;
    access_response(&reply, email, "revoked")?;
    operation.finish()?;
    Ok(json!({"share": share, "email": email}))
}

fn access_response(reply: &Value, email: &str, state: &str) -> Result<()> {
    if reply["email"] != email || mailbox(email)? != email || reply["state"] != state {
        return Err(Error::local(
            "The access reply differs from the requested recipient or operation",
        ));
    }
    match (state, reply.get("expires_at")) {
        ("invited", Some(Value::String(expiry))) => {
            timestamp(expiry)?;
        }
        ("granted" | "revoked", Some(Value::Null)) => {}
        _ => return Err(Error::local("Invalid expiry for the access state")),
    }
    Ok(())
}

struct Operation {
    directory: Dir,
    _lock: std::fs::File,
    name: String,
    key: String,
}

impl Operation {
    fn begin(
        session: &Session,
        verb: &str,
        share: &str,
        recipient: &str,
        target: &str,
    ) -> Result<Self> {
        let name = format!(
            "{}.json",
            local::hash(&local::canonical(&json!([
                session.transport.origin,
                session.user_id,
                verb,
                share,
                recipient,
                target
            ]))?)
        );
        let state = Dir::open(&session.state_dir, true)?;
        private_directory(&state)?;
        let directory = state.ensure("access")?;
        private_directory(&directory)?;
        let lock = directory.lock("operations.lock")?;
        let key = if directory.stat(&name)?.is_some() {
            required_id(&directory.json(&name)?, "key")?.to_owned()
        } else {
            let key = local::unique();
            directory.write_private_file(&name, &local::canonical(&json!({"key": key}))?)?;
            key
        };
        Ok(Self {
            directory,
            _lock: lock,
            name,
            key,
        })
    }

    fn post(&self, session: &Session, path: &str, body: &Value, status: u16) -> Result<Value> {
        self.post_interruptible(session, path, body, status, None)
    }

    fn post_interruptible(
        &self,
        session: &Session,
        path: &str,
        body: &Value,
        status: u16,
        stopped: Option<&Arc<AtomicBool>>,
    ) -> Result<Value> {
        for attempt in 0..3 {
            let request = session
                .request(Method::POST, path)
                .key(&self.key)
                .value(body)?;
            let result = if let Some(stopped) = stopped {
                request.interruptible(stopped).transfer_json(&[status])
            } else {
                request.json(&[status])
            };
            match result {
                Err(error) => {
                    if let Some(wait) = retry_delay(&error, attempt) {
                        if let Some(stopped) = stopped {
                            crate::transfer::Retry::interruptible(stopped).pause(wait)?;
                        } else {
                            thread::sleep(wait);
                        }
                        continue;
                    }
                    // A transport, decoding or sign-in failure leaves acceptance uncertain.
                    if error.rejects_operation() {
                        self.finish()?;
                    }
                    return Err(error);
                }
                Ok(reply) => return Ok(reply),
            }
        }
        unreachable!()
    }

    fn finish(&self) -> Result<()> {
        self.directory.remove_file(&self.name)?;
        self.directory.sync()
    }
}

fn retry_delay(error: &Error, attempt: u32) -> Option<Duration> {
    if !error.retryable() || attempt >= 2 {
        return None;
    }
    let base_ms = 100 << attempt;
    let jitter_ms = u64::from(uuid::Uuid::new_v4().as_bytes()[0]) % base_ms;
    let wait = error
        .retry_after
        .unwrap_or_default()
        .saturating_add(Duration::from_millis(base_ms + jitter_ms));
    // Leave the original operation key available rather than retrying before the server allows.
    (wait <= MAX_RETRY_WAIT).then_some(wait)
}

pub fn render(mut out: impl Write, command: &str, data: &Value) -> Result<()> {
    let availability = |item: &Value| {
        if item["online"] == true {
            "online"
        } else {
            "offline"
        }
    };
    let safe = crate::terminal_text;
    match command {
        "shares" => {
            let items = data["shares"].as_array().expect("validated share listing");
            if items.is_empty() {
                writeln!(out, "No accessible published shares.")?;
            }
            for item in items {
                writeln!(
                    out,
                    "{}  {}  {}  {}",
                    item["share"].as_str().unwrap_or(""),
                    crate::terminal_line(item["name"].as_str().unwrap_or("")),
                    item["publisher"]["email"].as_str().unwrap_or(""),
                    availability(item)
                )?;
            }
        }
        "describe" => {
            writeln!(
                out,
                "{} ({}) {}",
                crate::terminal_line(required_string(data, "name")?),
                availability(data),
                required_string(data, "share")?
            )?;
            writeln!(
                out,
                "Version {} · verified publisher {}",
                required_string(data, "version_id")?,
                required_string(&data["publisher"], "email")?
            )?;
            writeln!(
                out,
                "Input limit {} bytes · output limit {} bytes",
                data["max_input_bytes"], data["max_output_bytes"]
            )?;
            if let Some(seconds) = data["execution_budget_seconds"].as_u64() {
                writeln!(out, "Execution budget {seconds} seconds")?;
            }
            writeln!(
                out,
                "Cancellation {}",
                if data["can_cancel"] == true {
                    "supported"
                } else {
                    "unavailable"
                }
            )?;
            let description = required_string(data, "description")?;
            if !description.is_empty() {
                writeln!(out, "{}", safe(description))?;
            }
            write!(out, "Inputs ")?;
            render_contract(&mut out, &data["inputs"])?;
            write!(out, "Outputs ")?;
            render_contract(&mut out, &data["outputs"])?;
        }
        "access list" => {
            let items = data["items"].as_array().expect("validated access listing");
            if items.is_empty() {
                writeln!(out, "No invitations or grants.")?;
            }
            for item in items {
                write!(
                    out,
                    "{}  {}",
                    required_string(item, "email")?,
                    required_string(item, "state")?
                )?;
                if let Some(expiry) = item["expires_at"].as_str() {
                    write!(out, "  expires {expiry}")?;
                }
                writeln!(out)?;
            }
        }
        "access accept" => writeln!(out, "Access granted to {}", required_string(data, "share")?)?,
        "access revoke" => writeln!(
            out,
            "Access revoked for {} on {}",
            required_string(data, "email")?,
            required_string(data, "share")?
        )?,
        _ => writeln!(
            out,
            "Invitation for {} saved at {} (expires {})",
            required_string(data, "share")?,
            safe(required_string(data, "path")?),
            required_string(data, "expires_at")?
        )?,
    }
    Ok(())
}

fn render_contract(out: &mut impl Write, contract: &Value) -> Result<()> {
    // JSON keeps untrusted labels and paths quoted even in the human description.
    let text = serde_json::to_string(contract)
        .map_err(|_| Error::local("Could not render the published contract"))?;
    writeln!(out, "{}", crate::terminal_text(&text))?;
    Ok(())
}

pub fn report_invitation_failure(output: &Output, error: Error, share: &str) {
    let mut data = error.data();
    data["share"] = json!(share);
    data["recovery"] = json!(
        "Run enumeray access invite SHARE EMAIL from the project directory to recover the handoff"
    );
    if output.json && output.emit("invitation_error", data).is_ok() {
        return;
    }
    let mut diagnostics = io::stderr().lock();
    let _ = writeln!(
        diagnostics,
        "Share {share} is active. Invitation handoff failed. {error}"
    );
    let _ = writeln!(
        diagnostics,
        "Run enumeray access invite {share} EMAIL from the project directory to recover the handoff."
    );
    let _ = diagnostics.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as std_fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn test_directory() -> Dir {
        let parent = std_fs::canonicalize(std::env::temp_dir()).unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        parent
            .mkdir(&format!("enumeray-invitation-test-{}", local::unique()))
            .unwrap()
    }

    #[test]
    fn protected_invitation_install_refuses_overwrite_and_unsafe_copies() {
        let dir = test_directory();
        let original = b"private fixture";
        let path = dir.path.join("invitation.json");
        dir.write_private_file("invitation.json", original).unwrap();
        assert_eq!(
            dir.stat("invitation.json").unwrap().unwrap().st_mode & 0o777,
            0o600
        );
        assert!(
            dir.write_private_file("invitation.json", b"replacement")
                .is_err()
        );
        assert_eq!(
            read_private_file(&dir, "invitation.json", InvitationFile::OwnerFile).unwrap(),
            original
        );
        symlink(&path, dir.path.join("linked.json")).unwrap();
        assert!(read_private_file(&dir, "linked.json", InvitationFile::RecipientCopy).is_err());
        std_fs::hard_link(&path, dir.path.join("second-name.json")).unwrap();
        assert!(read_private_file(&dir, "invitation.json", InvitationFile::RecipientCopy).is_err());
        dir.remove_file("second-name.json").unwrap();
        std_fs::set_permissions(&path, std_fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(
            read_private_file(&dir, "invitation.json", InvitationFile::RecipientCopy).unwrap(),
            original
        );
        assert!(read_private_file(&dir, "invitation.json", InvitationFile::OwnerFile).is_err());
        std_fs::set_permissions(&path, std_fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_private_file(&dir, "invitation.json", InvitationFile::RecipientCopy).is_err());
        std_fs::remove_dir_all(dir.path).unwrap();
    }

    #[test]
    fn private_file_keeps_owner_read_and_write_under_restrictive_umask() {
        const CHILD_DIR: &str = "ENUMERAY_TEST_INVITATION_UMASK_DIR";
        if let Some(path) = std::env::var_os(CHILD_DIR) {
            let dir = Dir::open(Path::new(&path), false).unwrap();
            dir.write_private_file("invitation.json", b"private fixture")
                .unwrap();
            return;
        }
        let dir = test_directory();
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "umask 0277; exec \"$@\"", "invitation-mode-test"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "access::tests::private_file_keeps_owner_read_and_write_under_restrictive_umask",
            ])
            .env(CHILD_DIR, &dir.path)
            .output()
            .unwrap();
        assert!(status.status.success(), "fixture subprocess failed");
        assert_eq!(
            read_private_file(&dir, "invitation.json", InvitationFile::OwnerFile).unwrap(),
            b"private fixture"
        );
        std_fs::remove_dir_all(dir.path).unwrap();
    }

    #[test]
    fn invitation_root_requires_protected_ancestors_but_allows_sticky_temp_parent() {
        let parent = test_directory();
        let root = parent.mkdir("private-root").unwrap();
        std_fs::set_permissions(&parent.path, std_fs::Permissions::from_mode(0o777)).unwrap();
        assert!(safe_invitation_root(&root).is_err());
        std_fs::set_permissions(&parent.path, std_fs::Permissions::from_mode(0o1777)).unwrap();
        safe_invitation_root(&root).unwrap();
        assert!(safe_invitation_root(&parent).is_err());
        std_fs::remove_dir_all(parent.path).unwrap();
    }

    #[test]
    fn share_listing_accepts_the_wire_label_and_escapes_it_on_one_human_line() {
        let item = json!({
            "share": "sh_0123456789abcdef0123456789abcdef",
            "name": "First\tSecond\nThird\u{202e}",
            "publisher": {"user_id": "550e8400-e29b-41d4-a716-446655440000", "email": "owner@example.org"},
            "online": true
        });
        summary(&item).unwrap();
        let mut text = Vec::new();
        render(&mut text, "shares", &json!({"shares": [item]})).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("First\\tSecond\\nThird\\u{202e}"));
        assert_eq!(text.lines().count(), 1);
    }

    #[test]
    fn access_retry_after_sets_a_minimum_delay_with_bounded_retries() {
        let mut error = Error::service(429, &json!({"code": "rate_limited", "retryable": true}));
        error.retry_after = Some(Duration::from_secs(2));
        for (attempt, expected_ms) in [(0, 2100..2200), (1, 2200..2400)] {
            let delay = retry_delay(&error, attempt).unwrap();
            assert!(expected_ms.contains(&delay.as_millis()));
        }
        assert!(retry_delay(&error, 2).is_none());
        error.retry_after = Some(Duration::from_secs(3600));
        assert!(retry_delay(&error, 0).is_none());
    }
}
