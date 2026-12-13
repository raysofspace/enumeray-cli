use crate::local::{self, Dir, required_id, required_number, required_string};
use crate::net::{self, Session};
use crate::{Error, Output, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Method;
use rustix::fs::{self, Mode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::Path;
use std::thread;
use std::time::Duration;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const INVITATION_LIMIT: usize = 4096;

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

pub fn label(value: &str) -> Result<()> {
    if value.trim().is_empty() || value.chars().count() > 120 || value.chars().any(char::is_control)
    {
        return Err(Error::invalid(
            "Expected a display name of 1–120 characters without controls",
        ));
    }
    Ok(())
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
    let description = session
        .request(Method::GET, &format!("/shares/{share}"))
        .json(&[200])?;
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
    label(required_string(item, "name")?)?;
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

fn read_private_file(directory: &Dir, name: &str) -> Result<Vec<u8>> {
    let file = directory
        .file(name)
        .map_err(|_| Error::local("Expected a private regular invitation file with one link"))?;
    let private = |stat: &fs::Stat| {
        local::regular(stat)
            && stat.st_mode & 0o077 == 0
            && stat.st_uid == rustix::process::geteuid().as_raw()
    };
    let before =
        fs::fstat(&file).map_err(|_| Error::local("Could not check the invitation file"))?;
    if !private(&before) {
        return Err(Error::local(
            "The invitation file must be accessible only to its owner",
        ));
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
    session.verify()?;
    let target = directory
        .path
        .to_str()
        .ok_or_else(|| Error::invalid("The invitation path must use UTF-8"))?;
    let meta = directory.ensure(".enumeray")?;
    private_directory(&meta)?;
    let invitations = meta.ensure("invitations")?;
    private_directory(&invitations)?;
    let operation = Operation::begin(session, "invite", share, email, target)?;
    let reply = operation.post(
        session,
        &format!("/shares/{share}/invitations"),
        &json!({"email": email}),
        201,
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
    if !meta.is_bound_to(directory, ".enumeray")?
        || !invitations.is_bound_to(&meta, "invitations")?
    {
        return Err(Error::local(
            "The invitation directory changed before writing",
        ));
    }
    private_directory(&meta)?;
    private_directory(&invitations)?;
    let name = format!("{}.json", operation.key);
    let bytes = local::canonical(&reply)?;
    if invitations.stat(&name)?.is_some() {
        if read_private_file(&invitations, &name)? != bytes {
            return Err(Error::local(
                "The invitation path already contains different bytes",
            ));
        }
        invitations.sync()?;
    } else {
        invitations.write_new_atomically(&name, &bytes, Mode::RUSR | Mode::WUSR)?;
    }
    if !meta.is_bound_to(directory, ".enumeray")?
        || !invitations.is_bound_to(&meta, "invitations")?
    {
        return Err(Error::local(
            "The invitation directory changed before reporting",
        ));
    }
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
    let bytes = read_private_file(&parent, name)?;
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
    if mailbox(verified_email)? != invitation.email {
        return Err(Error::local(
            "The invitation is addressed to another verified account",
        ));
    }
    let share = invitation.share.as_str();
    if timestamp(&invitation.expires_at)? <= OffsetDateTime::now_utc() {
        // A successful redemption is durable even after the invitation itself expires.
        describe(session, share)?;
    } else {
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
            directory.write_json(&name, &json!({"key": key}))?;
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
        for attempt in 0.. {
            let result = session
                .request(Method::POST, path)
                .key(&self.key)
                .value(body)?
                .json(&[status]);
            match result {
                Err(error) if error.retryable() && attempt < 2 => {
                    thread::sleep(Duration::from_millis(100))
                }
                Err(error) => {
                    // A transport, decoding or sign-in failure leaves acceptance uncertain.
                    if error.request_id.is_some()
                        && !error.retryable()
                        && error.code != "unauthenticated"
                    {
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
                    safe(item["name"].as_str().unwrap_or("")),
                    item["publisher"]["email"].as_str().unwrap_or(""),
                    availability(item)
                )?;
            }
        }
        "describe" => {
            writeln!(
                out,
                "{} ({}) {}",
                safe(required_string(data, "name")?),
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

    #[test]
    fn protected_invitation_install_refuses_overwrite_and_unsafe_copies() {
        let parent = std_fs::canonicalize(std::env::temp_dir()).unwrap();
        let parent = Dir::open(&parent, false).unwrap();
        let name = format!("enumeray-invitation-test-{}", local::unique());
        let dir = parent.mkdir(&name).unwrap();
        let mode = Mode::RUSR | Mode::WUSR;
        let original = b"private fixture";
        let path = dir.path.join("invitation.json");
        dir.write_new_atomically("invitation.json", original, mode)
            .unwrap();
        assert_eq!(
            dir.stat("invitation.json").unwrap().unwrap().st_mode & 0o777,
            0o600
        );
        assert!(
            dir.write_new_atomically("invitation.json", b"replacement", mode)
                .is_err()
        );
        assert_eq!(
            read_private_file(&dir, "invitation.json").unwrap(),
            original
        );
        symlink(&path, dir.path.join("linked.json")).unwrap();
        assert!(read_private_file(&dir, "linked.json").is_err());
        std_fs::hard_link(&path, dir.path.join("second-name.json")).unwrap();
        assert!(read_private_file(&dir, "invitation.json").is_err());
        dir.remove_file("second-name.json").unwrap();
        std_fs::set_permissions(&path, std_fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_private_file(&dir, "invitation.json").is_err());
        std_fs::remove_dir_all(dir.path).unwrap();
    }
}
