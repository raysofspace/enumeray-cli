mod access;
mod auth;
mod auth_store;
mod collection;
mod data_tree;
mod input;
mod local;
mod logging;
mod net;
mod parameters;
mod publication;
mod recovery;
mod retained;
mod sharing;
mod submission;
mod transfer;
mod worker_session;

use serde_json::{Value, json};
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use std::{env, fmt};

const HELP: &str = "enumeray [--json] [-C DIR] <command>

Development build, API major 2.

  auth login|status|logout   Manage the active account
  share [PATH] [--name NAME] [--with EMAIL] [--max-parallel COUNT] [--max-queued LIMIT|unlimited] [--drain-on-stop]
                             [--max-input-bytes BYTES|default]
                             [--max-output-bytes BYTES|default]
                             Publish and serve a local program
  shares                     List accessible published shares
  describe SHARE             Show a published share's contract
  init SHARE [PATH]          Prepare a recipient workspace
  submit [SHARE] [--name NAME] [--invite-file PATH] [--inputs DIR] [--set KEY=JSON] [--wait]
                             Submit to a published share
  submit [SHARE] --validate-only [--inputs DIR] [--set KEY=JSON] [--expect-version ID]
                             Check inputs and report effective parameters
  submit --resume RUN [--wait]
                             Resume the saved request and input transfers
  runs                       List your retained service runs
  status [RUN] [--watch | --outputs]
                             List, watch or inspect local runs
  status --run-id RUN_ID --outputs
                             Inspect a retained service run's output inventory
  logs [RUN] [--follow] [--stream stdout|stderr|all]
                             Read retained logs for a workspace run
  logs --run-id RUN_ID [--follow] [--stream stdout|stderr|all]
                             Read retained logs by service run ID
  cancel [RUN] [--wait]      Request cancellation of an accepted workspace run
  cancel --run-id RUN_ID [--wait]
                             Request cancellation by service run ID
  collect [RUN] [--wait] [--output DIR | --file PATH]
                             Verify and save a workspace run's results
  collect --run-id RUN_ID [--output DIR] [--file PATH] [--wait]
                             Recover retained results from the service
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
    http_status: Option<u16>,
    code: String,
    message: Cow<'static, str>,
    local_io_failure: bool,
    retryable: bool,
    retry_after: Option<Duration>,
    request_id: Option<String>,
    operation_response: bool,
    details: Box<Value>,
}

impl Error {
    fn new(status: u8, code: &str, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status,
            http_status: None,
            code: code.to_owned(),
            message: message.into(),
            local_io_failure: false,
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

    fn with_local_io(mut self, cause: &io::Error) -> Self {
        self.local_io_failure = !matches!(
            cause.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ) && cause.raw_os_error()
            != Some(rustix::io::Errno::LOOP.raw_os_error());
        self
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
            429 => "Request rate allowance is exhausted. Retry the original request.",
            503 => "A required service is temporarily unavailable. Retry the original request.",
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
            "recovery_closed",
            "queue_full",
            "cancellation_unsupported",
            "invalid_transition",
            "invalid_request",
            "invalid_input",
            "stale_revision",
            "revision_conflict",
            "invalid_range",
            "range_invalid",
            "upload_expired",
            "blob_expired",
            "blob_conflict",
            "log_conflict",
            "digest_mismatch",
            "part_conflict",
            "parts_missing",
            "limit_exceeded",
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
        error.http_status = Some(status);
        if code == "cancellation_unsupported" {
            error.message = "The assigned job does not support cancellation".into();
        }
        if code == "recovery_closed" {
            error.message =
                "Recovery closed. Committed data remains available until expiry.".into();
        }
        let service_message = object["message"].as_str().unwrap_or_default();
        if code == "limit_exceeded"
            && let Some(measurement) = service_message.strip_prefix("Input inventory has ")
            && let Some((size, ceiling)) = measurement
                .strip_suffix(" bytes limit")
                .and_then(|message| message.split_once(" bytes, exceeding the "))
            && let (Ok(size), Ok(ceiling)) = (size.parse::<u64>(), ceiling.parse::<u64>())
        {
            error.message = "Input inventory exceeds the byte limit".into();
            error.details = Box::new(json!({"total_bytes": size, "max_input_bytes": ceiling}));
        }
        if status == 413
            && code == "limit_exceeded"
            && let Some(ceiling) = service_message
                .strip_prefix("The input file exceeds its ")
                .or_else(|| service_message.strip_prefix("The output file exceeds its "))
                .and_then(|rest| {
                    rest.strip_suffix(" bytes limit. Reduce the file size before retrying.")
                })
                .and_then(|value| value.parse::<u64>().ok())
        {
            error.message =
                format!("The file exceeds the service limit of {ceiling} bytes.").into();
        }
        if status == 503 && code == "unavailable" {
            error.message = match service_message {
                "Storage budget is temporarily exhausted. Retry the original request." => {
                    "Storage budget is temporarily exhausted. Retry the original request.".into()
                }
                "Bulk transfer capacity is busy. Retry the original request." => {
                    "Bulk transfer capacity is busy. Retry the original request.".into()
                }
                _ => error.message,
            };
        }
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

    fn with_recovery_action(mut self, action: &str) -> Self {
        if self.retryable() {
            let reason = self
                .message
                .trim_end_matches(". Retry the original request.");
            self.message = format!("{}. {action}", reason.trim_end_matches('.')).into();
        }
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
        out.write_str(&self.message)?;
        match self.code.as_str() {
            "binding_mismatch" => {
                if let (Some(service), Some(account)) = (
                    self.details["service"].as_str(),
                    self.details["user_id"].as_str(),
                ) {
                    write!(out, ". Use account {account} on {service}.")?;
                }
            }
            "version_changed" => {
                if let (Some(expected), Some(actual)) = (
                    self.details["expected_version_id"].as_str(),
                    self.details["version_id"].as_str(),
                ) {
                    write!(out, ". Expected {expected}, found {actual}.")?;
                }
            }
            "invalid_input" | "limit_exceeded" | "smoke_test_mismatch" => {
                if let Some(subject) = ["parameter", "input_path", "path"]
                    .into_iter()
                    .find_map(|field| self.details[field].as_str())
                {
                    write!(out, " ({})", terminal_line(subject))?;
                }
                if let (Some(size), Some(ceiling)) = (
                    self.details["total_bytes"].as_u64(),
                    self.details["max_input_bytes"].as_u64(),
                ) {
                    write!(out, ". Found {size} bytes with a limit of {ceiling} bytes.")?;
                }
            }
            "success_required" => {
                let observation = &self.details["observation"];
                if let Some(message) = submission::empty_result_outage_message(observation) {
                    write!(out, "\n  {message}")?;
                }
                if let (Some(state), Some(path)) =
                    (observation["state"].as_str(), self.details["path"].as_str())
                {
                    let completeness = if observation["result"]["complete"] == true {
                        "complete"
                    } else {
                        "incomplete"
                    };
                    write!(
                        out,
                        "\n  Execution {}, result {completeness} at {}",
                        terminal_line(state),
                        terminal_line(path)
                    )?;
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
    fn from(error: io::Error) -> Self {
        Self::local("Could not complete local filesystem or process I/O").with_local_io(&error)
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

    pub fn initialized(&self, data: Value, description: &str) -> Result<()> {
        if self.json {
            return self.emit("result", data);
        }
        let mut stdout = io::stdout().lock();
        writeln!(
            stdout,
            "Workspace {}",
            terminal_line(local::required_string(&data, "path")?)
        )?;
        for (field, label) in [
            ("created", "Created"),
            ("preserved", "Preserved"),
            ("missing", "Fill or verify"),
        ] {
            for path in data[field]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                writeln!(stdout, "{label} {}", terminal_line(path))?;
            }
        }
        if !description.is_empty() {
            writeln!(stdout, "\n{}", terminal_text(description))?;
        }
        stdout.flush()?;
        Ok(())
    }

    pub fn emit(&self, event: &str, data: Value) -> Result<()> {
        self.emit_to(io::stdout().lock(), event, data)
    }

    fn emit_to(&self, mut stdout: impl Write, event: &str, data: Value) -> Result<()> {
        if self.json {
            serde_json::to_writer(
                &mut stdout,
                &json!({"command": self.command, "event": event, "data": data}),
            )
            .map_err(|_| Error::local("Could not write command output"))?;
            writeln!(stdout)?;
        } else {
            match event {
                "ready" => {
                    writeln!(
                        stdout,
                        "{} {} ({}) is online",
                        data["share"].as_str().unwrap_or(""),
                        terminal_line(data["name"].as_str().unwrap_or("")),
                        data["version_id"].as_str().unwrap_or("")
                    )?;
                    if let Some(limit) = data["max_queued"].as_u64() {
                        writeln!(stdout, "Waiting runs allowed {limit}")?;
                    } else {
                        writeln!(stdout, "Waiting runs unlimited")?;
                    }
                    if let Some(bytes) = data["max_input_bytes"].as_u64() {
                        writeln!(stdout, "Input file bytes allowed per run {bytes}")?;
                    }
                    if let Some(bytes) = data["max_output_bytes"].as_u64() {
                        writeln!(stdout, "Output file bytes allowed per run {bytes}")?;
                    }
                }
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
                "availability" if self.command == "share" && data["online"] == false => {
                    writeln!(
                        stdout,
                        "{} is closed to submissions",
                        local::required_string(&data, "share")?
                    )?;
                }
                "result" if self.command == "share" && data["drained"] == true => {
                    writeln!(
                        stdout,
                        "{} finished draining",
                        local::required_string(&data, "share")?
                    )?;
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
                "result" if self.command == "submit" && data["parameter_sources"].is_object() => {
                    let share = local::required_string(&data, "share")?;
                    let version = local::required_string(&data, "version_id")?;
                    let availability = if data["online"] == true {
                        "online"
                    } else {
                        "offline"
                    };
                    writeln!(stdout, "Checked {share} ({version}, {availability})")?;
                    if let Some(parameters) = data["parameters"].as_object() {
                        for (name, value) in parameters {
                            let source = match data["parameter_sources"][name].as_str() {
                                Some("set") => "--set",
                                Some("file") => "parameters.json",
                                _ => "published default",
                            };
                            writeln!(
                                stdout,
                                "{name} = {} ({source})",
                                terminal_line(&value.to_string())
                            )?;
                        }
                    }
                }
                "result" if self.command == "runs" => retained::render_list(&mut stdout, &data)?,
                "result" if self.command == "status" && data["run_id"].is_string() => {
                    retained::render_status(&mut stdout, &data)?;
                }
                "result" | "status" if self.command == "status" => {
                    submission::render_status(&mut stdout, &data, false)?;
                }
                "result" if self.command == "cancel" => {
                    let id = if data["run_id"].is_string() {
                        local::required_id(&data, "run_id")?
                    } else {
                        local::required_string(&data, "local_id")?
                    };
                    let observation = &data["observation"];
                    let state = local::required_string(observation, "state")?;
                    let cancellation = local::required_string(observation, "cancellation")?;
                    writeln!(
                        stdout,
                        "{id} execution {state}, cancellation {cancellation}"
                    )?;
                }
                "result" | "pending" if self.command == "submit" && data["receipt"].is_object() => {
                    let id = local::required_string(&data, "local_id")?;
                    let path = terminal_line(local::required_string(&data, "path")?);
                    let state = data["collection"].as_str().unwrap_or("accepted");
                    writeln!(stdout, "{id} {path} ({state})")?;
                    if let Some(alias) = data["alias"].as_str() {
                        writeln!(stdout, "Alias {alias}")?;
                    }
                    let receipt = &data["receipt"];
                    let run = local::required_id(receipt, "run_id")?;
                    let version = local::required_id(receipt, "version_id")?;
                    writeln!(stdout, "Service run {run}, version {version}")?;
                    if let Some(message) =
                        submission::empty_result_outage_message(&data["observation"])
                    {
                        writeln!(stdout, "  {message}")?;
                    }
                }
                "result" | "pending" if self.command == "collect" && data["run_id"].is_string() => {
                    recovery::render(&mut stdout, &data)?;
                }
                "result" | "pending" => {
                    writeln!(
                        stdout,
                        "{} {} ({})",
                        data["local_id"].as_str().unwrap_or(""),
                        data["path"].as_str().unwrap_or(""),
                        data["collection"].as_str().unwrap_or("accepted")
                    )?;
                    if self.command == "collect"
                        && let Some(message) =
                            submission::empty_result_outage_message(&data["observation"])
                    {
                        writeln!(stdout, "  {message}")?;
                    }
                }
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
        limits: sharing::Limits,
        drain_on_stop: bool,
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
    Init {
        share: String,
        path: PathBuf,
    },
    Submit(submission::Options),
    Runs,
    RetainedStatus(String),
    Status(submission::Status),
    Logs {
        selector: Option<String>,
        options: logging::Options,
    },
    RetainedLogs {
        run_id: String,
        options: logging::Options,
    },
    Cancel {
        selector: Option<String>,
        wait: bool,
    },
    RetainedCancel {
        run_id: String,
        wait: bool,
    },
    Collect(submission::Collect),
    RetainedCollect(String, submission::Collect),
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
                Some(
                    "auth"
                        | "share"
                        | "shares"
                        | "describe"
                        | "access"
                        | "init"
                        | "submit"
                        | "runs"
                        | "status"
                        | "logs"
                        | "cancel"
                        | "collect"
                )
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
        [verb, share, rest @ ..] if *verb == "init" => {
            let path = match rest {
                [] => PathBuf::from("."),
                [marker] if *marker == "--" => PathBuf::from("."),
                [path] if !path.as_bytes().starts_with(b"-") => PathBuf::from(path),
                [marker, path] if *marker == "--" => PathBuf::from(path),
                _ => return Err(Error::usage()),
            };
            Command::Init {
                share: share_argument(share)?,
                path,
            }
        }
        [verb, rest @ ..] if *verb == "submit" => Command::Submit(parse_submit(rest)?),
        [verb, rest @ ..] if *verb == "runs" && positional(rest).is_empty() => Command::Runs,
        [verb, rest @ ..] if *verb == "status" => parse_status(rest)?,
        [verb, rest @ ..] if *verb == "logs" => parse_logs(rest)?,
        [verb, rest @ ..] if *verb == "cancel" => {
            let (mut selector, mut wait, mut literal) = (None, false, false);
            let mut run_id = None;
            let mut arguments = rest.iter();
            while let Some(argument) = arguments.next() {
                if !literal && run_id_option(argument, &mut arguments, &mut run_id)? {
                    continue;
                }
                match argument.to_str() {
                    Some("--") if !literal => literal = true,
                    Some("--wait") if !literal && !wait => wait = true,
                    Some(run) if selector.is_none() && submission::is_selector(run) => {
                        selector = Some(run.to_owned());
                    }
                    _ => return Err(Error::usage()),
                }
            }
            match run_id {
                Some(run_id) if selector.is_none() => Command::RetainedCancel { run_id, wait },
                Some(_) => return Err(Error::usage()),
                None => Command::Cancel { selector, wait },
            }
        }
        [verb, rest @ ..] if *verb == "collect" => {
            let mut options = submission::Collect {
                selector: None,
                wait: false,
                file: None,
                output: None,
            };
            let mut run_id = None;
            let mut literal = false;
            let mut arguments = rest.iter();
            while let Some(argument) = arguments.next() {
                if !literal {
                    if let Some(id) = value_option(argument, "--run-id", &mut arguments)? {
                        let id = id
                            .to_str()
                            .filter(|id| local::uuid(id))
                            .ok_or_else(Error::usage)?;
                        if run_id.replace(id.to_owned()).is_some() {
                            return Err(Error::usage());
                        }
                        continue;
                    }
                    if let Some(path) = path_option(argument, "--output", &mut arguments)? {
                        if options.output.replace(path.into()).is_some() {
                            return Err(Error::usage());
                        }
                        continue;
                    }
                    if let Some(path) = value_option(argument, "--file", &mut arguments)? {
                        let path = path.to_str().ok_or_else(Error::usage)?;
                        local::portable(path)?;
                        if options.file.replace(path.to_owned()).is_some() {
                            return Err(Error::usage());
                        }
                        continue;
                    }
                }
                match argument.to_str() {
                    Some("--") if !literal => literal = true,
                    Some("--wait") if !literal && !options.wait => options.wait = true,
                    Some(run) if options.selector.is_none() && submission::is_selector(run) => {
                        options.selector = Some(run.to_owned())
                    }
                    _ => return Err(Error::usage()),
                }
            }
            match run_id {
                Some(id) if options.selector.is_none() => Command::RetainedCollect(id, options),
                None if options.output.is_none() || options.file.is_none() => {
                    Command::Collect(options)
                }
                _ => return Err(Error::usage()),
            }
        }

        _ => return Err(Error::usage()),
    };
    Ok(Arguments { root, command })
}

fn parse_submit(args: &[&OsStr]) -> Result<submission::Options> {
    let mut options = submission::Options::default();
    let mut rest = args.iter();
    let mut literal = false;
    while let Some(argument) = rest.next() {
        if !literal {
            if let Some(run) = value_option(argument, "--resume", &mut rest)? {
                let run = run
                    .to_str()
                    .filter(|run| submission::is_selector(run))
                    .ok_or_else(Error::usage)?;
                if options.resume.replace(run.to_owned()).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(path) = path_option(argument, "--invite-file", &mut rest)? {
                if options.invite_file.replace(path.into()).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(name) = value_option(argument, "--name", &mut rest)? {
                let alias = name
                    .to_str()
                    .filter(|name| submission::is_selector(name))
                    .ok_or_else(Error::usage)?;
                if options.alias.replace(alias.to_owned()).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(path) = path_option(argument, "--inputs", &mut rest)? {
                if options.input_root.replace(path.into()).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(version) = value_option(argument, "--expect-version", &mut rest)? {
                let version = version
                    .to_str()
                    .filter(|value| local::uuid(value))
                    .ok_or_else(Error::usage)?;
                if options
                    .expected_version
                    .replace(version.to_owned())
                    .is_some()
                {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(assignment) = value_option(argument, "--set", &mut rest)? {
                options
                    .sets
                    .push(assignment.to_str().ok_or_else(Error::usage)?.to_owned());
                continue;
            }
            if let Some(value) = value_option(argument, "--wait-timeout", &mut rest)? {
                if options
                    .wait
                    .timeout
                    .replace(duration(value.to_str().ok_or_else(Error::usage)?)?)
                    .is_some()
                {
                    return Err(Error::usage());
                }
                continue;
            }
            match argument.to_str() {
                Some("--") => {
                    literal = true;
                    continue;
                }
                Some("--wait") if !options.wait.enabled => {
                    options.wait.enabled = true;
                    continue;
                }
                Some("--require-success") if !options.wait.require_success => {
                    options.wait.require_success = true;
                    continue;
                }
                Some("--validate-only") if !options.validate_only => {
                    options.validate_only = true;
                    continue;
                }
                _ => {}
            }
        }
        if options.share.replace(share_argument(argument)?).is_some() {
            return Err(Error::usage());
        }
    }
    if (!options.wait.enabled && (options.wait.timeout.is_some() || options.wait.require_success))
        || (options.validate_only
            && (options.wait.enabled || options.invite_file.is_some() || options.alias.is_some()))
        || (options.resume.is_some()
            && (options.share.is_some()
                || options.alias.is_some()
                || options.invite_file.is_some()
                || options.input_root.is_some()
                || options.expected_version.is_some()
                || !options.sets.is_empty()
                || options.validate_only))
    {
        return Err(Error::usage());
    }
    Ok(options)
}

fn parse_status(args: &[&OsStr]) -> Result<Command> {
    use submission::StatusMode;

    let mut options = submission::Status::default();
    let mut run_id = None;
    let mut literal = false;
    let mut arguments = args.iter();
    while let Some(argument) = arguments.next() {
        if !literal && run_id_option(argument, &mut arguments, &mut run_id)? {
            continue;
        }
        match argument.to_str() {
            Some("--") if !literal => literal = true,
            Some("--watch") if !literal && options.mode == StatusMode::Summary => {
                options.mode = StatusMode::Watch;
            }
            Some("--outputs") if !literal && options.mode == StatusMode::Summary => {
                options.mode = StatusMode::Outputs;
            }
            Some(run) if options.selector.is_none() && submission::is_selector(run) => {
                options.selector = Some(run.to_owned());
            }
            _ => return Err(Error::usage()),
        }
    }
    match run_id {
        Some(id) if options.selector.is_none() && options.mode == StatusMode::Outputs => {
            Ok(Command::RetainedStatus(id))
        }
        Some(_) => Err(Error::usage()),
        None => Ok(Command::Status(options)),
    }
}

fn parse_logs(args: &[&OsStr]) -> Result<Command> {
    use logging::{Filter, Stream};
    let mut rest = args.iter();
    let mut selector = None;
    let mut run_id = None;
    let mut filter = None;
    let mut follow = false;
    let mut literal = false;
    while let Some(argument) = rest.next() {
        if !literal {
            if *argument == "--" {
                literal = true;
                continue;
            }
            if run_id_option(argument, &mut rest, &mut run_id)? {
                continue;
            }
            if *argument == "--follow" && !follow {
                follow = true;
                continue;
            }
            if let Some(value) = value_option(argument, "--stream", &mut rest)? {
                let stream = match value.to_str() {
                    Some("all") => Filter::All,
                    Some("stdout") => Filter::Only(Stream::Stdout),
                    Some("stderr") => Filter::Only(Stream::Stderr),
                    _ => return Err(Error::usage()),
                };
                if filter.replace(stream).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
        }
        let run = argument
            .to_str()
            .filter(|value| submission::is_selector(value))
            .ok_or_else(Error::usage)?;
        if selector.replace(run.to_owned()).is_some() {
            return Err(Error::usage());
        }
    }
    let options = logging::Options {
        filter: filter.unwrap_or_default(),
        follow,
    };
    match run_id {
        Some(run_id) if selector.is_none() => Ok(Command::RetainedLogs { run_id, options }),
        Some(_) => Err(Error::usage()),
        None => Ok(Command::Logs { selector, options }),
    }
}

fn run_id_option<'a>(
    argument: &'a OsStr,
    rest: &mut std::slice::Iter<'a, &'a OsStr>,
    run_id: &mut Option<String>,
) -> Result<bool> {
    let Some(value) = value_option(argument, "--run-id", rest)? else {
        return Ok(false);
    };
    let id = value
        .to_str()
        .filter(|value| local::uuid(value))
        .ok_or_else(Error::usage)?;
    if run_id.replace(id.to_owned()).is_some() {
        return Err(Error::usage());
    }
    Ok(true)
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

fn path_option<'a>(
    argument: &'a OsStr,
    option: &str,
    rest: &mut std::slice::Iter<'_, &'a OsStr>,
) -> Result<Option<&'a OsStr>> {
    let path = value_option(argument, option, rest)?;
    if argument == option && path.is_some_and(|path| path.as_bytes().starts_with(b"-")) {
        return Err(Error::usage());
    }
    Ok(path)
}

fn share_byte_limit(value: &OsStr, diagnostic: &'static str) -> Result<Option<u64>> {
    let value = value.to_str().ok_or_else(Error::usage)?;
    if value == "default" {
        return Ok(None);
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|limit| {
            *limit <= data_tree::MAX_TOTAL && value.bytes().all(|byte| byte.is_ascii_digit())
        })
        .map(Some)
        .ok_or_else(|| Error::invalid(diagnostic))
}

fn parse_share(args: &[&OsStr]) -> Result<Command> {
    let mut rest = args.iter();
    let mut path = None;
    let mut name = None;
    let mut invite = None;
    let mut limits = sharing::Limits::default();
    let mut drain_on_stop = false;
    let mut literal = false;
    while let Some(arg) = rest.next() {
        if !literal {
            if *arg == "--" {
                literal = true;
                continue;
            }
            if *arg == "--drain-on-stop" {
                if std::mem::replace(&mut drain_on_stop, true) {
                    return Err(Error::usage());
                }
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
            if let Some(value) = value_option(arg, "--max-parallel", &mut rest)? {
                let count = value
                    .to_str()
                    .filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
                    .and_then(|text| text.parse::<NonZeroU32>().ok())
                    .ok_or_else(|| {
                        Error::invalid("Expected --max-parallel from 1 to 4294967295")
                    })?;
                if limits.parallel.replace(count).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(value) = value_option(arg, "--max-queued", &mut rest)? {
                let value = value.to_str().ok_or_else(Error::usage)?;
                let limit = if value == "unlimited" {
                    None
                } else {
                    Some(
                        value
                            .parse::<NonZeroU32>()
                            .ok()
                            .filter(|_| value.bytes().all(|byte| byte.is_ascii_digit()))
                            .ok_or_else(|| {
                                Error::invalid(
                                    "Expected --max-queued from 1 to 4294967295 or unlimited",
                                )
                            })?,
                    )
                };
                if limits.queued.replace(limit).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(value) = value_option(arg, "--max-input-bytes", &mut rest)? {
                let limit = share_byte_limit(
                    value,
                    "Expected --max-input-bytes from 0 to 1099511627776 or default",
                )?;
                if limits.input_bytes.replace(limit).is_some() {
                    return Err(Error::usage());
                }
                continue;
            }
            if let Some(value) = value_option(arg, "--max-output-bytes", &mut rest)? {
                let limit = share_byte_limit(
                    value,
                    "Expected --max-output-bytes from 0 to 1099511627776 or default",
                )?;
                if limits.output_bytes.replace(limit).is_some() {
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
        limits,
        drain_on_stop,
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
        Command::RetainedCollect(run_id, options) => {
            let base = local::resolve(
                &env::current_dir()?,
                args.root.as_deref().unwrap_or(Path::new(".")),
            );
            if args.root.is_some() && !std::fs::metadata(&base).is_ok_and(|entry| entry.is_dir()) {
                return Err(Error::local("Could not access a safe local path"));
            }
            return recovery::collect(&net::load_session()?, &base, &run_id, options, output);
        }
        command @ (Command::Runs
        | Command::RetainedStatus(_)
        | Command::RetainedLogs { .. }
        | Command::RetainedCancel { .. }) => {
            if let Some(path) = &args.root {
                let directory = local::resolve(&env::current_dir()?, path);
                if !std::fs::metadata(directory).is_ok_and(|entry| entry.is_dir()) {
                    return Err(Error::local("Could not access a safe local path"));
                }
            }
            let session = net::load_session()?;
            return match command {
                Command::Runs => finite(output, retained::list(&session)),
                Command::RetainedStatus(run_id) => {
                    finite(output, retained::status(&session, &run_id))
                }
                Command::RetainedLogs { run_id, options } => {
                    logging::read_retained(&session, &run_id, options, output)
                }
                Command::RetainedCancel { run_id, wait } => {
                    finite(output, retained::cancel(&session, &run_id, wait))
                }
                _ => unreachable!(),
            };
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
        Command::Share {
            path,
            name,
            invite,
            limits,
            drain_on_stop,
        } => {
            let project = local::Dir::open(&local::resolve(&root.path, &path), false)?;
            sharing::serve(
                &session,
                &project,
                name.as_deref(),
                invite.as_deref(),
                limits,
                drain_on_stop,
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
        Command::Init { share, path } => {
            submission::init(&session, &local::resolve(&root.path, &path), &share, output)
        }
        Command::Submit(options) => submission::submit(&session, &root, options, output),
        Command::Status(options) => submission::status(&session, &root, options, output),
        Command::Logs { selector, options } => {
            logging::read(&session, &root, selector.as_deref(), options, output)
        }
        Command::Cancel { selector, wait } => {
            submission::cancel(&session, &root, selector.as_deref(), wait, output)
        }
        Command::Collect(options) => submission::collect(&session, &root, options, output),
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
        Some("init") => "init",
        Some("submit") => "submit",
        Some("runs") => "runs",
        Some("status") => "status",
        Some("logs") => "logs",
        Some("cancel") => "cancel",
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
            Command::Init { .. } => "init",
            Command::Submit(_) => "submit",
            Command::Runs => "runs",
            Command::Status(_) | Command::RetainedStatus(_) => "status",
            Command::Logs { .. } | Command::RetainedLogs { .. } => "logs",
            Command::Cancel { .. } | Command::RetainedCancel { .. } => "cancel",
            Command::Collect(_) | Command::RetainedCollect(_, _) => "collect",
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
    fn workspace_worker_outage_appears_in_status_collection_and_waiting_submission() {
        let mut run: Value =
            serde_json::from_str(include_str!("../../../spec/verification/meter-run.json"))
                .unwrap();
        run["path"] = json!("/tmp/retained-outage-workspace/runs/r7k2a9c5x");
        run["observation"]["started_at"] = Value::Null;
        run["observation"]["state"] = json!("queued");
        run["observation"]["recovery"] = json!({"reason": "worker_unavailable", "deadline": "2026-12-13T09:00:05Z", "closed_at": null});
        run["observation"]["result"] = Value::Null;
        run["observation"]["expires_at"] = Value::Null;
        run["observation"]["finished_at"] = Value::Null;
        run["observation"]["logs_closed"] = json!(false);
        run["collection"] = json!("absent");
        let open = json!({"runs": [&run]});

        run["observation"]["state"] = json!("cancelled");
        run["observation"]["cancellation"] = json!("confirmed");
        run["observation"]["recovery"]["closed_at"] = json!("2026-12-13T09:00:06Z");
        run["observation"]["finished_at"] = json!("2026-12-13T09:00:06Z");
        run["observation"]["expires_at"] = json!("2026-12-18T09:00:06Z");
        run["observation"]["logs_closed"] = json!(true);
        run["observation"]["result"] = json!({"complete": false, "entries": []});
        run["collection"] = json!("verified");
        let closed = "Cancelled before launch because the pinned version stayed unavailable";
        let waiting = "Waiting for the pinned version to become available on the worker";
        let mut ordinary = run.clone();
        ordinary["observation"]["recovery"]["reason"] = json!("execution_or_delivery");
        let mut found = Vec::new();
        for (command, event, data) in [
            ("status", "status", open),
            ("status", "result", json!({"runs": [&run]})),
            ("collect", "result", run.clone()),
            ("submit", "result", run.clone()),
            ("collect", "result", ordinary),
        ] {
            let mut human = Vec::new();
            Output {
                command,
                json: false,
            }
            .emit_to(&mut human, event, data.clone())
            .unwrap();
            let human = String::from_utf8(human).unwrap();
            found.push((
                human.matches(waiting).count(),
                human.matches(closed).count(),
            ));
            let mut structured = Vec::new();
            Output {
                command,
                json: true,
            }
            .emit_to(&mut structured, event, data.clone())
            .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&structured).unwrap(),
                json!({"command": command, "event": event, "data": data})
            );
        }
        assert_eq!(found, [(1, 0), (0, 1), (0, 1), (0, 1), (0, 0)]);
        let failure = Error::new(
            1,
            "success_required",
            "The collected run did not succeed with a complete result",
        )
        .with_details(run);
        let human_failure = failure.to_string();
        assert!(human_failure.contains(closed));
        assert!(human_failure.contains("Execution cancelled, result incomplete at /tmp/retained-outage-workspace/runs/r7k2a9c5x"));
        assert_eq!(
            failure.data()["message"],
            "The collected run did not succeed with a complete result"
        );
        for execution in ["failed", "succeeded"] {
            let data = json!({"path": "/tmp/workspace/runs/r123", "observation": {
                "state": execution, "result": {"complete": false, "entries": []}
            }});
            let failure = Error::new(
                1,
                "success_required",
                "The collected run did not succeed with a complete result",
            )
            .with_details(data.clone());
            let human = failure.to_string();
            assert!(human.contains(&format!(
                "Execution {execution}, result incomplete at /tmp/workspace/runs/r123"
            )));
            assert!(!human.contains(closed));
            assert_eq!(failure.data()["observation"], data["observation"]);
            assert_eq!(
                failure.data()["message"],
                "The collected run did not succeed with a complete result"
            );
        }
    }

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

    #[test]
    fn reservation_refusal_reports_only_the_effective_file_limit() {
        for purpose in ["input", "output"] {
            let failure = Error::service(
                413,
                &json!({"code": "limit_exceeded", "retryable": false,
                         "message": format!("The {purpose} file exceeds its 48 bytes limit. Reduce the file size before retrying.")}),
            );
            assert!(
                failure.data()["message"]
                    .as_str()
                    .unwrap()
                    .contains("48 bytes")
            );
            assert!(failure.to_string().contains("48 bytes"));
            assert!(!failure.retryable());
        }
        let unknown = Error::service(
            413,
            &json!({"code": "limit_exceeded", "message": "The input file exceeds its 48 bytes limit. Private text."}),
        );
        assert!(!unknown.to_string().contains("Private text"));
    }

    #[test]
    fn recognized_capacity_pressure_shows_the_retry_path() {
        let failure = Error::service(
            503,
            &json!({"code": "unavailable", "retryable": true,
                     "message": "Storage budget is temporarily exhausted. Retry the original request."}),
        );
        assert!(failure.retryable());
        assert_eq!(
            failure.to_string(),
            "Storage budget is temporarily exhausted. Retry the original request."
        );
        let recovery = failure.with_recovery_action("Resume with `enumeray submit --resume r123`.");
        assert_eq!(
            recovery.data()["message"],
            "Storage budget is temporarily exhausted. Resume with `enumeray submit --resume r123`."
        );
    }
}
