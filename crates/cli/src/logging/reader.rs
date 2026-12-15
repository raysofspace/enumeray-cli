use super::{Filter, MAX_OFFSET, Options, RECORD_BYTES, Record, Stream};
use crate::local::Dir;
use crate::net::{InterruptibleRequest, Session, check_interrupt, with_cursor};
use crate::{Error, Output, Result, submission, terminal_text, transfer};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::Method;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Seek, Write};
use std::os::fd::AsFd;
use std::time::Duration;

const PAGE_LIMIT: usize = if cfg!(enumeray_log_fixture) { 3 } else { 100 };
const PAGE_BYTES: usize = PAGE_LIMIT * (87_384 + 96) + 4096;
const SPOOL_BYTES: u64 = if cfg!(enumeray_log_fixture) {
    4096
} else {
    1 << 30
};
const HEADER: &[u8] = br#"{"command":"logs","event":"result","data":{"items":["#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    items: Vec<Record>,
    next_cursor: String,
    snapshot_end: bool,
    closed: bool,
    #[serde(deserialize_with = "nullable_offset")]
    truncated_at: Option<u64>,
}

fn nullable_offset<'de, D: Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<u64>, D::Error> {
    Option::deserialize(input)
}

pub(crate) fn read(
    session: &Session,
    workspace: &Dir,
    selector: Option<&str>,
    options: Options,
    output: &Output,
) -> Result<u8> {
    let (local_id, run) = submission::accepted_log_run(session, workspace, selector)?;
    read_run(session, &run, Some(&local_id), options, output)
}

pub(crate) fn read_retained(
    session: &Session,
    run: &str,
    options: Options,
    output: &Output,
) -> Result<u8> {
    read_run(session, run, None, options, output)
}

fn read_run(
    session: &Session,
    run: &str,
    local_id: Option<&str>,
    options: Options,
    output: &Output,
) -> Result<u8> {
    let session = session.clone();
    let endpoint = format!(
        "/runs/{run}/logs?stream={}&limit={PAGE_LIMIT}",
        options.filter.name()
    );
    let follow = options.follow;
    let requests = InterruptibleRequest::open(
        "Log reading stopped",
        move |(cursor, drained): (Option<String>, bool), stopped| {
            let wait = if follow && drained { 2 } else { 0 };
            let path = format!("{endpoint}&wait={wait}");
            let path = match cursor {
                Some(cursor) => with_cursor(&path, &cursor)?,
                None => path,
            };
            transfer::Retry::default().run(|| {
                check_interrupt(stopped, "Log reading stopped")?;
                session
                    .request(Method::GET, &path)
                    .timeout(Duration::from_secs(30))
                    .json_bounded(&[200], PAGE_BYTES)
            })
        },
    )?;
    let mut sink = Sink::new(output, &options, run, local_id)?;
    let diagnostic = match &sink {
        Sink::Human(human) => human.diagnostic(),
        _ => None,
    };
    let consumed = consume(&requests, &options, &mut sink);
    let payload_started =
        matches!(&sink, Sink::Human(human) if human.stdout.raw_started || human.stderr.raw_started);
    let result = match consumed {
        Ok((closed, truncated)) => sink.finish(closed, truncated, || requests.check()),
        Err(error) => {
            if let Sink::Human(mut human) = sink {
                let _ = human.finish();
            }
            Err(error)
        }
    };
    match result {
        Ok(()) => Ok(0),
        Err(error) => {
            let error = if local_id.is_none() {
                retained_log_error(error, run, &options, output.json)
            } else {
                error
            };
            if output.json {
                return Err(error);
            }
            report_human_error(error, diagnostic, payload_started, Diagnostic::write)
        }
    }
}

fn report_human_error(
    error: Error,
    diagnostic: Option<Diagnostic>,
    payload_started: bool,
    write: impl FnOnce(Diagnostic, &str) -> Result<()>,
) -> Result<u8> {
    let diagnostic = diagnostic.unwrap_or(Diagnostic::Tty);
    // The usual stderr error cannot mix with payload before any has been emitted.
    if write(diagnostic, &format!("enumeray: {error}")).is_err() && !payload_started {
        return Err(error);
    }
    Ok(error.status)
}

fn retained_log_error(mut error: Error, run: &str, options: &Options, json: bool) -> Error {
    let stream = options.filter.name();
    let follow = if options.follow { " --follow" } else { "" };
    let json = if json { " --json" } else { "" };
    let recovery = format!(
        "Run `enumeray logs --run-id {run} --stream {stream}{follow}{json}` to replay retained history."
    );
    if error.code == "log_gap" {
        error.message = format!("{}. {recovery}", error.message.trim_end_matches('.')).into();
    } else {
        error = error.with_recovery_action(&recovery);
    }
    error.with_details(json!({"run_id": run}))
}

fn consume(
    requests: &InterruptibleRequest<(Option<String>, bool)>,
    options: &Options,
    sink: &mut Sink<'_>,
) -> Result<(bool, Option<u64>)> {
    let follow = options.follow;
    let mut cursor = None;
    let mut drained = false;
    let mut last = None;
    let mut truncated = None;
    loop {
        let reply = requests.request((cursor.clone(), drained))?;
        let page: Page = serde_json::from_value(reply).map_err(|_| invalid_page())?;
        if page.items.len() > PAGE_LIMIT
            || page.next_cursor.is_empty()
            || page.next_cursor.len() > 2048
            || (!page.snapshot_end && cursor.as_ref() == Some(&page.next_cursor))
            || page.truncated_at.is_some_and(|offset| offset > MAX_OFFSET)
            || truncated.is_some_and(|offset| page.truncated_at != Some(offset))
        {
            return Err(invalid_page());
        }
        let mut previous = None;
        for item in &page.items {
            if item.offset > MAX_OFFSET
                || !options.filter.includes(item.stream)
                || previous.is_some_and(|offset| item.offset <= offset)
            {
                return Err(invalid_page());
            }
            previous = Some(item.offset);
            let bytes = STANDARD.decode(&item.data).map_err(|_| invalid_page())?;
            if bytes.is_empty() || bytes.len() > RECORD_BYTES {
                return Err(invalid_page());
            }
            if last.is_some_and(|offset| item.offset <= offset) {
                if follow {
                    continue;
                }
                return Err(invalid_page());
            }
            if matches!(options.filter, Filter::All)
                && item.offset != last.map_or(0, |offset| offset + 1)
            {
                return Err(Error::new(
                    1,
                    "log_gap",
                    "Retained log history has an unavailable offset",
                ));
            }
            requests.check()?;
            sink.item(item, &bytes)?;
            last = Some(item.offset);
        }
        if truncated.is_none()
            && let Some(offset) = page.truncated_at
        {
            requests.check()?;
            sink.truncated(offset)?;
            truncated = Some(offset);
        }
        if (follow && page.closed) || (!follow && page.snapshot_end) {
            requests.check()?;
            return Ok((page.closed, truncated));
        }
        // A cursor becomes reusable only after its complete page is consumed.
        cursor = Some(page.next_cursor);
        drained = page.snapshot_end;
    }
}

fn invalid_page() -> Error {
    Error::new(
        1,
        "invalid_log_page",
        "The service returned invalid log history",
    )
}

enum Sink<'a> {
    Finite(Spool),
    Follow(&'a Output),
    Human(Human),
}

impl<'a> Sink<'a> {
    fn new(
        output: &'a Output,
        options: &Options,
        run: &str,
        local_id: Option<&str>,
    ) -> Result<Self> {
        if output.json {
            if options.follow {
                return Ok(Self::Follow(output));
            }
            return Ok(Self::Finite(Spool::open(run, local_id, options.filter)?));
        }
        Ok(Self::Human(Human {
            filter: options.filter,
            stdout: Text::stdout(),
            stderr: Text::stderr(),
            retained: local_id.is_none(),
        }))
    }

    fn item(&mut self, item: &Record, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Finite(spool) => spool.item(item),
            Self::Follow(output) => output.emit("log", record_value(item)),
            Self::Human(human) => human.item(item.stream, bytes),
        }
    }

    fn truncated(&mut self, offset: u64) -> Result<()> {
        match self {
            Self::Finite(_) => Ok(()),
            Self::Follow(output) => output.emit("truncated", json!({"truncated_at": offset})),
            Self::Human(human) => human.truncated(offset),
        }
    }

    fn finish(
        self,
        closed: bool,
        truncated: Option<u64>,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Finite(spool) => spool.finish(closed, truncated, check),
            Self::Follow(output) => output.emit(
                "result",
                json!({"closed": closed, "truncated_at": truncated}),
            ),
            Self::Human(mut human) => human.finish(),
        }
    }
}

fn record_value(item: &Record) -> Value {
    json!({"offset": item.offset, "stream": item.stream, "data": item.data})
}

struct Spool {
    file: File,
    bytes: u64,
    first: bool,
    retry: String,
}

impl Spool {
    fn open(run: &str, local_id: Option<&str>, filter: Filter) -> Result<Self> {
        let temp = std::env::temp_dir().canonicalize()?;
        let file = Dir::open(&temp, false)?.private_scratch()?;
        let stream = filter.name();
        let retry = match local_id {
            Some(id) => format!(
                "From the selected workspace, run `enumeray logs {id} --stream {stream} --follow --json`."
            ),
            None => {
                format!("Run `enumeray logs --run-id {run} --stream {stream} --follow --json`.")
            }
        };
        let mut spool = Self {
            file,
            bytes: 0,
            first: true,
            retry,
        };
        spool.write(HEADER)?;
        Ok(spool)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let written = self.bytes + bytes.len() as u64;
        if written > SPOOL_BYTES {
            let mut error = Error::new(
                1,
                "log_output_too_large",
                "The finite log result exceeds its output limit",
            );
            error.message = format!("{}. {}", error.message, self.retry).into();
            return Err(error);
        }
        self.file.write_all(bytes)?;
        self.bytes = written;
        Ok(())
    }

    fn item(&mut self, item: &Record) -> Result<()> {
        if !self.first {
            self.write(b",")?;
        }
        self.first = false;
        self.write(&serde_json::to_vec(item).map_err(|_| invalid_page())?)
    }

    fn finish(
        mut self,
        closed: bool,
        truncated: Option<u64>,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let truncated = truncated.map_or_else(|| "null".to_owned(), |offset| offset.to_string());
        self.write(format!("],\"closed\":{closed},\"truncated_at\":{truncated}}}}}\n").as_bytes())?;
        self.file.sync_all()?;
        self.file.rewind()?;
        check()?;
        let mut stdout = io::stdout().lock();
        io::copy(&mut self.file, &mut stdout)?;
        stdout.flush()?;
        Ok(())
    }
}

struct Human {
    filter: Filter,
    stdout: Text,
    stderr: Text,
    retained: bool,
}

enum Diagnostic {
    Stdout,
    Stderr,
    Tty,
}

impl Diagnostic {
    fn write(self, message: &str) -> Result<()> {
        let message = terminal_text(message);
        match self {
            Self::Stdout => writeln!(io::stdout().lock(), "{message}")?,
            Self::Stderr => writeln!(io::stderr().lock(), "{message}")?,
            Self::Tty => writeln!(
                OpenOptions::new().write(true).open("/dev/tty")?,
                "{message}"
            )?,
        }
        Ok(())
    }
}

impl Human {
    fn item(&mut self, stream: Stream, bytes: &[u8]) -> Result<()> {
        match stream {
            Stream::Stdout => self.stdout.write(bytes, &mut io::stdout().lock()),
            Stream::Stderr => self.stderr.write(bytes, &mut io::stderr().lock()),
        }
    }

    fn diagnostic(&self) -> Option<Diagnostic> {
        if self.stderr.terminal || !self.filter.includes(Stream::Stderr) {
            Some(Diagnostic::Stderr)
        } else if self.stdout.terminal || !self.filter.includes(Stream::Stdout) {
            Some(Diagnostic::Stdout)
        } else {
            None
        }
    }

    fn truncated(&mut self, offset: u64) -> Result<()> {
        let message = format!("enumeray: logs truncated at offset {offset}");
        if let Some(diagnostic) = self.diagnostic() {
            diagnostic.write(&message)?;
        } else if self.retained {
            let _ = Diagnostic::Tty.write(&message);
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.stdout.finish(&mut io::stdout().lock())?;
        self.stderr.finish(&mut io::stderr().lock())
    }
}

struct Text {
    terminal: bool,
    raw_started: bool,
    suffix: Vec<u8>,
}

impl Text {
    fn stdout() -> Self {
        Self {
            terminal: io::stdout().is_terminal(),
            raw_started: false,
            suffix: Vec::new(),
        }
    }

    fn stderr() -> Self {
        Self {
            terminal: io::stderr().is_terminal(),
            raw_started: false,
            suffix: Vec::new(),
        }
    }

    fn write_raw(
        &mut self,
        mut bytes: &[u8],
        mut write: impl FnMut(&[u8]) -> io::Result<usize>,
    ) -> Result<()> {
        while !bytes.is_empty() {
            match write(bytes) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(written) => {
                    self.raw_started = true;
                    bytes = &bytes[written..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn write(&mut self, bytes: &[u8], out: &mut (impl Write + AsFd)) -> Result<()> {
        if !self.terminal {
            // Buffered stdout can accept a short fragment before a failing flush.
            // Count only writes to the redirected descriptor itself.
            return self.write_raw(bytes, |bytes| {
                rustix::io::write(out.as_fd(), bytes).map_err(Into::into)
            });
        }
        let mut combined = std::mem::take(&mut self.suffix);
        combined.extend_from_slice(bytes);
        let mut remaining = combined.as_slice();
        while !remaining.is_empty() {
            match std::str::from_utf8(remaining) {
                Ok(text) => {
                    out.write_all(terminal_text(text).as_bytes())?;
                    break;
                }
                Err(error) => {
                    let (valid, invalid) = remaining.split_at(error.valid_up_to());
                    let valid = std::str::from_utf8(valid).expect("UTF-8 validator's valid prefix");
                    out.write_all(terminal_text(valid).as_bytes())?;
                    let Some(length) = error.error_len() else {
                        self.suffix.extend_from_slice(invalid);
                        break;
                    };
                    let (invalid, rest) = invalid.split_at(length);
                    escaped_bytes(invalid, out)?;
                    remaining = rest;
                }
            }
        }
        out.flush()?;
        Ok(())
    }

    fn finish(&mut self, out: &mut impl Write) -> Result<()> {
        if self.terminal {
            escaped_bytes(&self.suffix, out)?;
            out.flush()?;
        }
        Ok(())
    }
}

fn escaped_bytes(bytes: &[u8], out: &mut impl Write) -> io::Result<()> {
    for byte in bytes {
        write!(out, "\\x{byte:02X}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_payload_starts_only_after_a_successful_write() {
        let mut text = Text {
            terminal: false,
            raw_started: false,
            suffix: Vec::new(),
        };
        let mut unavailable = &mut [][..];
        assert!(
            text.write_raw(b"output", |bytes| unavailable.write(bytes))
                .is_err()
        );
        assert!(!text.raw_started);

        let mut one_byte = [0];
        let mut partial = &mut one_byte[..];
        assert!(
            text.write_raw(b"output", |bytes| partial.write(bytes))
                .is_err()
        );
        assert!(text.raw_started);
        assert_eq!(one_byte, [b'o']);
    }

    #[test]
    fn raw_log_write_bypasses_the_std_output_buffer() {
        struct BufferedDescriptor(io::BufWriter<File>);
        impl AsFd for BufferedDescriptor {
            fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
                self.0.get_ref().as_fd()
            }
        }
        impl Write for BufferedDescriptor {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.0.flush()
            }
        }
        let mut out = BufferedDescriptor(io::BufWriter::new(File::open("/dev/null").unwrap()));
        let mut text = Text {
            terminal: false,
            raw_started: false,
            suffix: Vec::new(),
        };
        assert!(text.write(b"short chunk", &mut out).is_err());
        assert!(!text.raw_started);
        assert!(out.0.buffer().is_empty());
    }

    #[test]
    fn retained_raw_log_error_falls_back_to_standard_diagnostic_only_before_payload() {
        let run = "550e8400-e29b-41d4-a716-446655440003";
        let options = Options {
            filter: Filter::All,
            follow: true,
        };
        for payload_started in [false, true] {
            let error = retained_log_error(Error::network(), run, &options, false);
            let result = report_human_error(error, None, payload_started, |sink, _| {
                assert!(matches!(sink, Diagnostic::Tty));
                Err(Error::local("No controlling terminal"))
            });
            if payload_started {
                assert_eq!(result.unwrap(), 1);
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.code, "network_error");
                assert!(error.retryable());
                assert!(error.message.contains(run));
            }
        }
    }

    #[test]
    fn workspace_raw_log_first_page_failure_is_reported_without_controlling_terminal() {
        let mut attempted = false;
        let failure = report_human_error(Error::network(), None, false, |sink, _| {
            assert!(matches!(sink, Diagnostic::Tty));
            attempted = true;
            Err(Error::local("No controlling terminal"))
        });
        assert!(attempted);
        assert_eq!(failure.unwrap_err().code, "network_error");
    }

    #[test]
    fn retained_log_failure_keeps_identity_and_the_replay_options() {
        let run = "550e8400-e29b-41d4-a716-446655440003";
        let options = Options {
            filter: Filter::Only(Stream::Stderr),
            follow: true,
        };
        let error = retained_log_error(Error::network(), run, &options, true);
        assert_eq!(error.code, "network_error");
        assert!(error.retryable());
        assert_eq!(error.data()["run_id"], run);
        assert!(error.message.ends_with(&format!(
            "Run `enumeray logs --run-id {run} --stream stderr --follow --json` to replay retained history."
        )));
        let error = retained_log_error(Error::network(), run, &options, false);
        assert!(error.message.ends_with(&format!(
            "Run `enumeray logs --run-id {run} --stream stderr --follow` to replay retained history."
        )));

        let request_id = "550e8400-e29b-41d4-a716-446655440020";
        for (status, code) in [(404, "not_found"), (410, "run_expired")] {
            let service = Error::service(status, &json!({"code": code, "request_id": request_id}));
            let error = retained_log_error(service, run, &options, true);
            assert_eq!(error.code, code);
            assert!(!error.retryable());
            assert_eq!(error.data()["run_id"], run);
            assert_eq!(error.data()["request_id"], request_id);
            assert!(!error.message.contains("enumeray logs"));
        }
    }

    #[test]
    fn finite_overflow_keeps_the_log_selector_in_the_follow_hint() {
        let run = "550e8400-e29b-41d4-a716-446655440003";
        let filter = Filter::Only(Stream::Stderr);
        for (local_id, hint) in [
            (
                Some("LocalRun"),
                "From the selected workspace, run `enumeray logs LocalRun --stream stderr --follow --json`."
                    .to_owned(),
            ),
            (
                None,
                format!("Run `enumeray logs --run-id {run} --stream stderr --follow --json`."),
            ),
        ] {
            let mut spool = Spool::open(run, local_id, filter).unwrap();
            spool.bytes = SPOOL_BYTES;
            let error = spool.write(b"x").unwrap_err();
            assert_eq!(error.code, "log_output_too_large");
            assert!(!error.retryable());
            assert!(error.message.ends_with(&hint));
        }
    }
}
