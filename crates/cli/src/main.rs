mod access;
mod auth;
mod auth_store;
mod local;
mod net;
mod parameters;
mod publication;
mod sharing;
mod submission;
mod worker_session;

use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use std::{env, fmt};

const HELP: &str = "enumeray [--json] [-C DIR] <command>

Development build, API major 2.

  auth login|status|logout   Manage the active account
  share [PATH] [--name NAME] [--with EMAIL]
                             Publish and serve a local executable
  shares                     List accessible published shares
  describe SHARE             Show a published share's contract
  submit [SHARE] [--invite-file PATH] [--wait]
                             Submit to a published share
  collect RUN [--wait]       Verify and save a workspace run's results
  access invite SHARE EMAIL  Create a private invitation file
  access list SHARE          List invitations and grants
  access accept --invite-file PATH
                             Redeem a private invitation
  access revoke SHARE EMAIL  Revoke invitations and access

Use --help or --version without a deployment.";

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct Error {
    status: u8,
    code: String,
    message: &'static str,
    retryable: bool,
    retry_after: Option<Duration>,
    request_id: Option<String>,
    operation_response: bool,
    details: Box<Value>,
}

impl Error {
    fn new(status: u8, code: &str, message: &'static str) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message,
            retryable: false,
            retry_after: None,
            request_id: None,
            operation_response: false,
            details: Box::new(Value::Null),
        }
    }

    pub fn invalid(message: &'static str) -> Self {
        Self::new(2, "invalid_input", message)
    }

    pub fn local(message: &'static str) -> Self {
        Self::new(1, "local_error", message)
    }

    pub fn corruption() -> Self {
        Self::new(
            1,
            "integrity_error",
            "Downloaded bytes do not match the finalized result",
        )
    }

    fn usage() -> Self {
        Self::new(
            2,
            "invalid_invocation",
            "Invalid enumeray invocation. Use --help for available commands.",
        )
    }

    pub fn network() -> Self {
        let mut error = Self::new(
            1,
            "network_error",
            "Could not complete the authenticated HTTPS request",
        );
        error.retryable = true;
        error
    }

    pub fn service(status: u16, object: &Value) -> Self {
        let message = match status {
            401 => "Authentication failed. Sign in again.",
            403 => "The authenticated account cannot perform this operation",
            404 => "The requested resource is unavailable",
            409 => "The operation conflicts with current service state",
            410 => "The requested resource has expired",
            429 | 503 => "The service is temporarily at capacity",
            _ => "The service rejected the request",
        };
        let accepted = [
            "unauthenticated",
            "forbidden",
            "not_found",
            "key_conflict",
            "key_expired",
            "already_granted",
            "cursor_expired",
            "invalid_cursor",
            "in_progress",
            "stale_lease",
            "share_offline",
            "version_changed",
            "run_expired",
            "queue_full",
            "invalid_request",
            "invalid_input",
            "stale_revision",
            "revision_conflict",
            "invalid_range",
            "upload_expired",
            "capacity",
            "rate_limited",
            "unavailable",
            "execution_pending",
            "transfer_pending",
            "scope_required",
            "conflict",
        ];
        let code = object["code"]
            .as_str()
            .filter(|code| accepted.contains(code))
            .unwrap_or("service_error");
        let mut error = Self::new(1, code, message);
        error.request_id = object["request_id"]
            .as_str()
            .filter(|id| local::uuid(id))
            .map(str::to_owned);
        // A server error can arrive after the operation committed.
        error.operation_response =
            matches!(status, 400..=499) && status != 401 && error.request_id.is_some();
        error.retryable = !matches!(status, 300..=399 | 401 | 403 | 404 | 410)
            && object["retryable"]
                .as_bool()
                .unwrap_or(matches!(status, 429 | 503));
        error
    }

    fn before_operation(mut self) -> Self {
        self.operation_response = false;
        self
    }

    fn rejects_operation(&self) -> bool {
        self.operation_response && !self.retryable && self.code != "unauthenticated"
    }

    pub fn retryable(&self) -> bool {
        self.retryable
    }

    fn binding_mismatch(message: &'static str, binding: &Value, id_key: &str) -> Self {
        let mut error = Self::new(1, "binding_mismatch", message);
        let origin = binding["service"].as_str().filter(|value| {
            reqwest::Url::parse(value).is_ok_and(|url| {
                url.scheme() == "https" && url.origin().ascii_serialization() == *value
            })
        });
        let user_id = binding
            .get(id_key)
            .and_then(Value::as_str)
            .filter(|id| local::uuid(id));
        if let (Some(origin), Some(user_id)) = (origin, user_id) {
            error = error.with_details(json!({"service": origin, "user_id": user_id}));
        }
        error
    }

    pub fn with_details(mut self, data: Value) -> Self {
        self.details = Box::new(data);
        self
    }

    fn data(&self) -> Value {
        let mut data = self.details.as_object().cloned().unwrap_or_default();
        data.insert("code".into(), json!(self.code));
        data.insert("message".into(), json!(self.message));
        data.insert("retryable".into(), json!(self.retryable));
        if let Some(id) = &self.request_id {
            data.insert("request_id".into(), json!(id));
        }
        Value::Object(data)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.message)?;
        match self.code.as_str() {
            "binding_mismatch" => {
                if let (Some(service), Some(account)) = (
                    self.details["service"].as_str(),
                    self.details["user_id"].as_str(),
                ) {
                    write!(out, ". Use account {account} on {service}.")?;
                }
            }
            "release_unavailable" => {
                if let Some(version) = self.details["version_id"].as_str() {
                    write!(out, " Active version {version}.")?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::local("Could not complete local filesystem or process I/O")
    }
}

pub struct Output {
    command: &'static str,
    json: bool,
}

impl Output {
    pub fn submission_notice(&self, local_id: &str, publisher: &str) -> Result<()> {
        if self.json {
            return Ok(());
        }
        let publisher = terminal_text(publisher);
        let mut stderr = io::stderr().lock();
        writeln!(
            stderr,
            "Run {local_id}. Inputs go through the service to the worker of verified publisher {publisher}."
        )?;
        stderr.flush()?;
        Ok(())
    }

    pub fn emit(&self, event: &str, data: Value) -> Result<()> {
        let mut stdout = io::stdout().lock();
        if self.json {
            serde_json::to_writer(
                &mut stdout,
                &json!({"command": self.command, "event": event, "data": data}),
            )
            .map_err(|_| Error::local("Could not write command output"))?;
            writeln!(stdout)?;
        } else {
            match event {
                "ready" => writeln!(
                    stdout,
                    "{} {} ({}) is online",
                    data["share"].as_str().unwrap_or(""),
                    terminal_line(data["name"].as_str().unwrap_or("")),
                    data["version_id"].as_str().unwrap_or("")
                )?,
                "result" if self.command == "help" => writeln!(stdout, "{HELP}")?,
                "result" if self.command == "version" => writeln!(
                    stdout,
                    "enumeray {} (API major 2, development only)",
                    env!("CARGO_PKG_VERSION")
                )?,
                "invited" => access::render(&mut stdout, "access invite", &data)?,
                "result"
                    if matches!(self.command, "shares" | "describe")
                        || self.command.starts_with("access ") =>
                {
                    access::render(&mut stdout, self.command, &data)?;
                }
                "result" if self.command == "share" => {}
                "result" if self.command.starts_with("auth ") => {
                    if data["signed_in"] == true {
                        writeln!(
                            stdout,
                            "Signed in to {} as {} ({})",
                            data["service"].as_str().unwrap_or_default(),
                            data["email"].as_str().unwrap_or_default(),
                            data["user_id"].as_str().unwrap_or_default()
                        )?;
                    } else {
                        writeln!(
                            stdout,
                            "Signed out of {}",
                            data["service"].as_str().unwrap_or_default()
                        )?;
                    }
                }
                "result" | "pending" => writeln!(
                    stdout,
                    "{} {} ({})",
                    data["local_id"].as_str().unwrap_or(""),
                    data["path"].as_str().unwrap_or(""),
                    data["collection"].as_str().unwrap_or("accepted")
                )?,
                "interrupted" => {}
                _ => {}
            }
        }
        stdout.flush()?;
        Ok(())
    }
}

fn terminal_line(value: &str) -> String {
    terminal_text(value)
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

fn terminal_text(value: &str) -> String {
    let mut rendered = String::new();
    for character in value.chars() {
        let unsafe_control = (character.is_control() && !matches!(character, '\n' | '\t'))
            || matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if unsafe_control {
            rendered.extend(character.escape_default());
        } else {
            rendered.push(character);
        }
    }
    rendered
}

enum Command {
    Help,
    Version,
    Auth(auth::Action),
    Share {
        path: PathBuf,
        name: Option<String>,
        invite: Option<String>,
    },
    Shares,
    Describe(String),
    Invite {
        share: String,
        email: String,
    },
    AccessList(String),
    Accept(PathBuf),
    Revoke {
        share: String,
        email: String,
    },
    Submit {
        share: Option<String>,
        invite_file: Option<PathBuf>,
        wait: bool,
        timeout: Option<Duration>,
        require_success: bool,
    },
    Collect {
        run: String,
        wait: bool,
    },
}

struct Arguments {
    root: Option<PathBuf>,
    command: Command,
}

fn parse(values: &[OsString]) -> Result<Arguments> {
    let mut args = Vec::new();
    let mut root = None;
    let mut mode = false;
    let mut iter = values.iter();
    let mut literal = false;
    while let Some(value) = iter.next() {
        if !literal && value == "--json" {
            if mode {
                return Err(Error::usage());
            }
            mode = true;
        } else if !literal && value == "-C" {
            if root.is_some() {
                return Err(Error::usage());
            }
            root = Some(PathBuf::from(iter.next().ok_or_else(Error::usage)?));
        } else {
            literal |= value == "--";
            args.push(value.as_os_str());
        }
    }
    let command = match args.as_slice() {
        [x] if *x == "--help" || *x == "-h" => Command::Help,
        [x] if *x == "--version" => Command::Version,
        [verb, flag]
            if matches!(
                verb.to_str(),
                Some("auth" | "share" | "shares" | "describe" | "access" | "submit" | "collect")
            ) && help_flag(flag) =>
        {
            Command::Help
        }
        [verb, subcommand, flag]
            if *verb == "access"
                && matches!(
                    subcommand.to_str(),
                    Some("invite" | "list" | "accept" | "revoke")
                )
                && help_flag(flag) =>
        {
            Command::Help
        }
        [verb, operation, flag]
            if *verb == "auth"
                && matches!(operation.to_str(), Some("login" | "status" | "logout"))
                && help_flag(flag) =>
        {
            Command::Help
        }
        [verb, operation] if *verb == "auth" => Command::Auth(match operation.to_str() {
            Some("login") => auth::Action::Login,
            Some("status") => auth::Action::Status,
            Some("logout") => auth::Action::Logout,
            _ => return Err(Error::usage()),
        }),
        [verb, rest @ ..] if *verb == "share" => parse_share(rest)?,
        [verb, rest @ ..] if *verb == "shares" && positional(rest).is_empty() => Command::Shares,
        [verb, rest @ ..] if *verb == "describe" => match positional(rest).as_slice() {
            [share] => Command::Describe(share_argument(share)?),
            _ => return Err(Error::usage()),
        },
        [verb, subcommand, rest @ ..] if *verb == "access" => parse_access(subcommand, rest)?,
        [verb, rest @ ..] if *verb == "submit" || *verb == "collect" => {
            let mut rest = rest.iter();
            let mut selection = None;
            let mut invite_file = None;
            let mut wait = false;
            let mut timeout = None;
            let mut require_success = false;
            let mut literal = false;
            while let Some(arg) = rest.next() {
                if !literal
                    && *verb == "submit"
                    && let Some(path) = value_option(arg, "--invite-file", &mut rest)?
                {
                    if invite_file.replace(path.into()).is_some() {
                        return Err(Error::usage());
                    }
                    continue;
                }
                let arg = arg.to_str().ok_or_else(Error::usage)?;
                match arg {
                    "--" if !literal => literal = true,
                    "--wait" if !literal && !wait => wait = true,
                    "--require-success" if !literal && *verb == "submit" && !require_success => {
                        require_success = true
                    }
                    "--wait-timeout" if !literal && *verb == "submit" && timeout.is_none() => {
                        timeout = Some(duration(
                            rest.next()
                                .and_then(|s| s.to_str())
                                .ok_or_else(Error::usage)?,
                        )?);
                    }
                    flag if !literal
                        && *verb == "submit"
                        && timeout.is_none()
                        && flag.starts_with("--wait-timeout=") =>
                    {
                        timeout = Some(duration(flag.trim_start_matches("--wait-timeout="))?);
                    }
                    item if selection.is_none() && (literal || !item.starts_with('-')) => {
                        selection = Some(item.to_owned())
                    }
                    _ => return Err(Error::usage()),
                }
            }
            if *verb == "submit" {
                if selection
                    .as_deref()
                    .is_some_and(|share| !local::share_ref(share))
                    || (!wait && (timeout.is_some() || require_success))
                {
                    return Err(Error::usage());
                }
                Command::Submit {
                    share: selection,
                    invite_file,
                    wait,
                    timeout,
                    require_success,
                }
            } else {
                let selection = selection.ok_or_else(Error::usage)?;
                if !submission::is_selector(&selection) {
                    return Err(Error::usage());
                }
                Command::Collect {
                    run: selection,
                    wait,
                }
            }
        }
        _ => return Err(Error::usage()),
    };
    Ok(Arguments { root, command })
}

fn help_flag(value: &OsStr) -> bool {
    value == "--help" || value == "-h"
}

fn share_argument(value: &OsStr) -> Result<String> {
    value
        .to_str()
        .filter(|share| local::share_ref(share))
        .map(str::to_owned)
        .ok_or_else(Error::usage)
}

fn positional<'a>(args: &[&'a OsStr]) -> Vec<&'a OsStr> {
    let mut literal = false;
    args.iter()
        .copied()
        .filter(|arg| {
            if !literal && *arg == "--" {
                literal = true;
                return false;
            }
            true
        })
        .collect()
}

fn value_option<'a>(
    argument: &'a OsStr,
    option: &str,
    rest: &mut std::slice::Iter<'_, &'a OsStr>,
) -> Result<Option<&'a OsStr>> {
    let value = if argument == option {
        Some(*rest.next().ok_or_else(Error::usage)?)
    } else {
        argument
            .as_bytes()
            .strip_prefix(option.as_bytes())
            .and_then(|suffix| suffix.strip_prefix(b"="))
            .map(OsStr::from_bytes)
    };
    if value.is_some_and(OsStr::is_empty) {
        return Err(Error::usage());
    }
    Ok(value)
}

fn parse_share(args: &[&OsStr]) -> Result<Command> {
    let mut rest = args.iter();
    let mut path = None;
    let mut name = None;
    let mut invite = None;
    let mut literal = false;
    while let Some(arg) = rest.next() {
        if !literal {
            if *arg == "--" {
                literal = true;
                continue;
            }
            if let Some(value) = value_option(arg, "--name", &mut rest)? {
                let value = value.to_str().ok_or_else(Error::usage)?;
                publication::label(value)?;
                if value.chars().any(char::is_control) {
                    return Err(Error::invalid(
                        "Display names passed with --name cannot contain control characters",
                    ));
                }
                if name.replace(value.to_owned()).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(value) = value_option(arg, "--with", &mut rest)? {
                let email = access::mailbox(value.to_str().ok_or_else(Error::usage)?)?;
                if invite.replace(email).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
        }
        if (!literal && arg.as_bytes().starts_with(b"-"))
            || path.replace(PathBuf::from(arg)).is_some()
        {
            return Err(Error::usage());
        }
    }
    Ok(Command::Share {
        path: path.unwrap_or_else(|| PathBuf::from(".")),
        name,
        invite,
    })
}

fn parse_access(command: &OsStr, args: &[&OsStr]) -> Result<Command> {
    if command == "accept" {
        let mut rest = args.iter();
        let first = rest.next().ok_or_else(Error::usage)?;
        let path = value_option(first, "--invite-file", &mut rest)?.ok_or_else(Error::usage)?;
        if !positional(rest.as_slice()).is_empty() {
            return Err(Error::usage());
        }
        return Ok(Command::Accept(path.into()));
    }
    match (command.to_str(), positional(args).as_slice()) {
        (Some("list"), [share]) => Ok(Command::AccessList(share_argument(share)?)),
        (Some(verb @ ("invite" | "revoke")), [share, email]) => {
            let share = share_argument(share)?;
            let email = access::mailbox(email.to_str().ok_or_else(Error::usage)?)?;
            Ok(if verb == "invite" {
                Command::Invite { share, email }
            } else {
                Command::Revoke { share, email }
            })
        }
        _ => Err(Error::usage()),
    }
}

fn duration(value: &str) -> Result<Duration> {
    let (amount, suffix) = value
        .split_at_checked(value.len().checked_sub(1).ok_or_else(Error::usage)?)
        .ok_or_else(Error::usage)?;
    if amount.is_empty() || !amount.bytes().all(|c| c.is_ascii_digit()) {
        return Err(Error::usage());
    }
    let amount = amount.parse::<u64>().map_err(|_| Error::usage())?;
    let factor = match suffix {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err(Error::usage()),
    };
    let seconds = amount
        .checked_mul(factor)
        .filter(|n| (1..=4_294_967_295).contains(n))
        .ok_or_else(Error::usage)?;
    Ok(Duration::from_secs(seconds))
}

fn run(args: Arguments, output: &Output) -> Result<u8> {
    match args.command {
        Command::Help => {
            output.emit("result", json!({"help": HELP}))?;
            return Ok(0);
        }
        Command::Version => {
            output.emit(
                "result",
                json!({"version": env!("CARGO_PKG_VERSION"), "api_major": 2}),
            )?;
            return Ok(0);
        }
        _ => {}
    }
    let current = env::current_dir()?;
    let current = local::resolve(&current, args.root.as_deref().unwrap_or(Path::new(".")));
    let root = local::Dir::open(&current, false)?;
    if let Command::Auth(action) = args.command {
        output.emit("result", auth::execute(action)?)?;
        return Ok(0);
    }
    let session = net::load_session()?;
    match args.command {
        Command::Share { path, name, invite } => {
            let project = local::Dir::open(&local::resolve(&root.path, &path), false)?;
            sharing::serve(
                &session,
                &project,
                name.as_deref(),
                invite.as_deref(),
                output,
            )
        }
        Command::Shares => finite(output, access::shares(&session)),
        Command::Describe(share) => finite(output, access::describe(&session, &share)),
        Command::Invite { share, email } => {
            finite(output, access::invite(&session, &root, &share, &email))
        }
        Command::AccessList(share) => finite(output, access::list(&session, &share)),
        Command::Accept(path) => finite(output, access::accept(&session, &root, &path, None)),
        Command::Revoke { share, email } => {
            finite(output, access::revoke(&session, &share, &email))
        }
        Command::Submit {
            share,
            invite_file,
            wait,
            timeout,
            require_success,
        } => submission::submit(
            &session,
            &root,
            share.as_deref(),
            invite_file.as_deref(),
            submission::Wait {
                enabled: wait,
                timeout,
                require_success,
            },
            output,
        ),
        Command::Collect { run, wait } => submission::collect(&session, &root, &run, wait, output),
        _ => unreachable!(),
    }
}

fn finite(output: &Output, result: Result<Value>) -> Result<u8> {
    output.emit("result", result?)?;
    Ok(0)
}

fn invocation_command(values: &[OsString]) -> &'static str {
    let mut values = values.iter();
    let mut words = std::iter::from_fn(|| {
        while let Some(value) = values.next() {
            match value.to_str() {
                Some("-C") => {
                    values.next()?;
                }
                Some("--json") => {}
                Some(word) => return Some(word),
                None => return None,
            }
        }
        None
    });
    match words.next() {
        Some("share") => "share",
        Some("shares") => "shares",
        Some("describe") => "describe",
        Some("submit") => "submit",
        Some("collect") => "collect",
        Some("auth") => match words.next() {
            Some("login") => "auth login",
            Some("status") => "auth status",
            Some("logout") => "auth logout",
            _ => "auth",
        },
        Some("access") => match words.next() {
            Some("invite") => "access invite",
            Some("list") => "access list",
            Some("accept") => "access accept",
            Some("revoke") => "access revoke",
            _ => "access",
        },
        _ => "enumeray",
    }
}

fn main() -> ExitCode {
    // Rust-created descriptors are close-on-exec. Cover descriptors inherited
    // from the caller before any of the CLI or supervisor's subprocesses start.
    close_fds::set_fds_cloexec(3, &[]);
    let mut argv = env::args_os();
    let program = argv.next();
    let values: Vec<_> = argv.collect();
    if program
        .as_deref()
        .is_some_and(|name| name == sharing::SUPERVISOR)
    {
        return match values.as_slice() {
            [job, release, mono, wall] => {
                let validity = mono.to_str().zip(wall.to_str()).and_then(|(mono, wall)| {
                    worker_session::Validity::from_local_arguments(mono, wall)
                });
                if validity.is_some_and(|validity| {
                    sharing::supervise(Path::new(job), Path::new(release), validity).is_ok()
                }) {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            _ => ExitCode::FAILURE,
        };
    }
    let json = values
        .iter()
        .take_while(|value| *value != "--")
        .any(|value| value == "--json");
    let parsed = parse(&values);
    let command = match &parsed {
        Ok(Arguments { command, .. }) => match command {
            Command::Help => "help",
            Command::Version => "version",
            Command::Auth(action) => action.command(),
            Command::Share { .. } => "share",
            Command::Shares => "shares",
            Command::Describe(_) => "describe",
            Command::Invite { .. } => "access invite",
            Command::AccessList(_) => "access list",
            Command::Accept(_) => "access accept",
            Command::Revoke { .. } => "access revoke",
            Command::Submit { .. } => "submit",
            Command::Collect { .. } => "collect",
        },
        Err(_) => invocation_command(&values),
    };
    let output = Output { command, json };
    let status = match parsed.and_then(|arguments| run(arguments, &output)) {
        Ok(status) => status,
        Err(error) => {
            if json {
                let event = if error.status == 130 {
                    "interrupted"
                } else {
                    "error"
                };
                let _ = output.emit(event, error.data());
            } else {
                eprintln!("{error}");
            }
            error.status
        }
    };
    ExitCode::from(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_error_does_not_definitively_reject_the_operation() {
        let id = "550e8400-e29b-41d4-a716-446655440000";
        let failure = Error::service(
            500,
            &json!({"code": "internal_error", "retryable": false, "request_id": id}),
        );
        assert_eq!(failure.request_id.as_deref(), Some(id));
        assert!(!failure.retryable());
        assert!(!failure.rejects_operation());

        let denial = Error::service(
            403,
            &json!({"code": "forbidden", "retryable": false, "request_id": id}),
        );
        assert!(denial.rejects_operation());
    }
}
