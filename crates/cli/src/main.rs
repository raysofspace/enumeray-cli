mod auth;
mod auth_store;
mod local;
mod net;
mod publication;
mod sharing;
mod submission;
mod worker_session;

use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use std::{env, fmt};

const HELP: &str = "enumeray [--json] [-C DIR] <command>\n\nDevelopment build, API major 2.\n\n  auth login|status|logout   Manage the active account\n  share [PATH]               Publish and serve a local executable\n  submit SHARE [--wait]      Submit to a published share\n  collect RUN [--wait]       Verify and save a workspace run's results\n\nUse --help or --version without a deployment.";

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct Error {
    status: u8,
    code: String,
    message: &'static str,
    retryable: bool,
    request_id: Option<String>,
    details: Box<Value>,
}

impl Error {
    fn new(status: u8, code: &str, message: &'static str) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message,
            retryable: false,
            request_id: None,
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
        error.retryable = !matches!(status, 300..=399 | 401 | 403 | 404 | 410)
            && object["retryable"]
                .as_bool()
                .unwrap_or(matches!(status, 429 | 503));
        error
    }

    pub fn retryable(&self) -> bool {
        self.retryable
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
        out.write_str(self.message)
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
        let publisher: String = publisher.chars().flat_map(|character| {
            let terminal_control = character.is_control()
                || matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if terminal_control { character.escape_default().collect::<Vec<_>>() } else { vec![character] }
        }).collect();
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
                    data["name"].as_str().unwrap_or(""),
                    data["version_id"].as_str().unwrap_or("")
                )?,
                "result" if self.command == "help" => writeln!(stdout, "{HELP}")?,
                "result" if self.command == "version" => writeln!(
                    stdout,
                    "enumeray {} (API major 2, development only)",
                    env!("CARGO_PKG_VERSION")
                )?,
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

enum Command {
    Help,
    Version,
    Auth(auth::Action),
    Share(PathBuf),
    Submit {
        share: String,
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
            if matches!(verb.to_str(), Some("auth" | "share" | "submit" | "collect"))
                && (*flag == "--help" || *flag == "-h") =>
        {
            Command::Help
        }
        [verb, operation, flag]
            if *verb == "auth"
                && matches!(operation.to_str(), Some("login" | "status" | "logout"))
                && (*flag == "--help" || *flag == "-h") =>
        {
            Command::Help
        }
        [verb, operation] if *verb == "auth" => Command::Auth(match operation.to_str() {
            Some("login") => auth::Action::Login,
            Some("status") => auth::Action::Status,
            Some("logout") => auth::Action::Logout,
            _ => return Err(Error::usage()),
        }),
        [verb] if *verb == "share" => Command::Share(PathBuf::from(".")),
        [verb, path] if *verb == "share" && !path.as_encoded_bytes().starts_with(b"-") => {
            Command::Share(path.into())
        }
        [verb, delimiter, path] if *verb == "share" && *delimiter == "--" => {
            Command::Share(path.into())
        }
        [verb, rest @ ..] if *verb == "submit" || *verb == "collect" => {
            let mut rest = rest.iter();
            let mut selection = None;
            let mut wait = false;
            let mut timeout = None;
            let mut require_success = false;
            let mut literal = false;
            while let Some(arg) = rest.next() {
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
            let selection = selection.ok_or_else(Error::usage)?;
            if *verb == "submit" {
                if !local::share_ref(&selection)
                    || (!wait && (timeout.is_some() || require_success))
                {
                    return Err(Error::usage());
                }
                Command::Submit {
                    share: selection,
                    wait,
                    timeout,
                    require_success,
                }
            } else {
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
        Command::Share(path) => {
            let project = local::Dir::open(&local::resolve(&root.path, &path), false)?;
            sharing::serve(&session, &project, output)
        }
        Command::Submit {
            share,
            wait,
            timeout,
            require_success,
        } => submission::submit(
            &session,
            &root,
            &share,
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
            Command::Share(_) => "share",
            Command::Submit { .. } => "submit",
            Command::Collect { .. } => "collect",
        },
        Err(_) => values
            .iter()
            .find_map(|value| match value.to_str() {
                Some("share") => Some("share"),
                Some("submit") => Some("submit"),
                Some("collect") => Some("collect"),
                Some("auth") => Some("auth"),
                _ => None,
            })
            .unwrap_or("enumeray"),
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
