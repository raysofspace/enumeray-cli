mod bulk;

use crate::auth::{Active, Deadline, Deployment};
use crate::local::{Dir, JSON_LIMIT, canonical, decode};
use crate::worker_session::{TransferAuthority, Validity};
use crate::{Error, Result};
use bytes::Bytes;
use reqwest::blocking::{Client as HttpClient, Response};
use reqwest::{
    Method, StatusCode, Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue, RETRY_AFTER},
    redirect::Policy,
};
use serde::Deserialize;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};

pub(crate) use bulk::BulkResponse;

const KEYRING_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u32,
    service: String,
    issuer: String,
    client_id: String,
}

#[derive(Clone)]
pub struct Session {
    pub transport: Transport,
    pub user_id: String,
    pub state_dir: PathBuf,
    active: Arc<Active>,
}

pub(crate) fn load_deployment() -> Result<Deployment> {
    let settings = match env::var_os("ENUMERAY_CONFIG") {
        Some(value) => {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return Err(Error::invalid("ENUMERAY_CONFIG must be absolute"));
            }
            path
        }
        None => xdg_dir("XDG_CONFIG_HOME", ".config")?.join("enumeray/config.json"),
    };
    let file_name = settings
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| Error::invalid("Invalid configuration path"))?;
    let directory = Dir::open(settings.parent().unwrap_or(Path::new("/")), false)
        .map_err(|_| Error::local("Could not find the Enumeray deployment configuration"))?;
    let config: Config = serde_json::from_value(directory.json(file_name)?)
        .map_err(|_| Error::invalid("Invalid Enumeray configuration"))?;
    if config.schema_version != 1
        || config.client_id.trim().is_empty()
        || config.client_id.chars().any(char::is_control)
    {
        return Err(Error::invalid("Invalid Enumeray configuration"));
    }
    let service = trusted_url(&config.service)?;
    if service.path() != "/" {
        return Err(Error::invalid(
            "The service setting must be an HTTPS origin",
        ));
    }
    trusted_url(&config.issuer)?;
    let origin = service.origin().ascii_serialization();
    Ok(Deployment {
        transport: Transport::new(origin)?,
        issuer: config.issuer,
        client_id: config.client_id,
        state_dir: xdg_dir("XDG_STATE_HOME", ".local/state")?.join("enumeray"),
    })
}

pub fn load_session() -> Result<Session> {
    Session::open(
        load_deployment()?,
        Validity::budget(KEYRING_TIMEOUT),
        &AtomicBool::new(false),
    )
}

impl Session {
    fn open(deployment: Deployment, deadline: Validity, stopped: &AtomicBool) -> Result<Self> {
        let active = Active::open(deployment, deadline, stopped)?
            .ok_or_else(|| Error::local("No active account. Run enumeray auth login."))?;
        Ok(Self {
            transport: active.deployment.transport.clone(),
            user_id: active.user_id()?,
            state_dir: active.deployment.state_dir.clone(),
            active,
        })
    }

    pub fn reload(&self, deadline: Validity, stopped: &AtomicBool) -> Result<Self> {
        let session = Self::open(self.active.deployment.clone(), deadline, stopped)?;
        if self.user_id != session.user_id {
            return Err(Error::local(
                "The configured owner session changed during sharing",
            ));
        }
        Ok(session)
    }

    pub fn verify(&self) -> Result<()> {
        self.verify_until(Validity::budget(REQUEST_TIMEOUT))
    }

    pub fn verify_until(&self, deadline: Validity) -> Result<()> {
        let account = self
            .request(Method::GET, "/me")
            .authorize_until(deadline)
            .timeout(deadline.remaining()?)
            .json(&[200])?;
        self.active.confirm_account(&account)
    }

    pub(crate) fn verify_interruptible(&self, stopped: &Arc<AtomicBool>) -> Result<()> {
        let account = self
            .request(Method::GET, "/me")
            .interruptible(stopped)
            .transfer_json(&[200])?;
        self.active.confirm_account(&account)
    }

    pub(crate) fn verify_for_submit(&self, deadline: Option<Instant>) -> Result<()> {
        let request = self.request(Method::GET, "/me");
        let request = match deadline {
            Some(deadline) => request.collection_until(deadline),
            None => request,
        };
        let account = request.transfer_json(&[200])?;
        self.active.confirm_account(&account)
    }

    pub fn request(&self, method: Method, path: &str) -> Request {
        self.transport
            .user_request(method, path, Arc::clone(&self.active))
    }

    pub fn has_bearer(&self, token: &str) -> Result<bool> {
        self.active.has_bearer(token)
    }
}

fn xdg_dir(variable: &str, home_suffix: &str) -> Result<PathBuf> {
    if let Some(path) = env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(path);
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| Error::local("Could not locate the user home directory"))?;
    Ok(home.join(home_suffix))
}

pub(crate) fn trusted_url(setting: &str) -> Result<Url> {
    let url = https_url(setting)?;
    if url.query().is_some() {
        return Err(Error::invalid("Invalid HTTPS configuration URL"));
    }
    Ok(url)
}

pub(crate) fn https_url(setting: &str) -> Result<Url> {
    let url = Url::parse(setting).map_err(|_| Error::invalid("Invalid HTTPS configuration URL"))?;
    if !setting.trim().eq(setting)
        || setting.chars().any(char::is_control)
        || url.scheme() != "https"
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || setting.split_once("://").is_some_and(|(_, rest)| {
            rest.split(['/', '?', '#'])
                .next()
                .is_some_and(|authority| authority.contains('@'))
        })
        || url.fragment().is_some()
    {
        return Err(Error::invalid("Invalid HTTPS configuration URL"));
    }
    Ok(url)
}

pub fn bearer_valid(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 8192
        && token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._~+/=".contains(&c))
}

#[derive(Clone)]
pub struct Transport {
    client: HttpClient,
    bulk: bulk::Transport,
    pub origin: String,
}

impl Transport {
    fn new(origin: String) -> Result<Self> {
        let builder = HttpClient::builder()
            .https_only(true)
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(REQUEST_TIMEOUT);
        let roots = if let Some(path) = env::var_os("SSL_CERT_FILE") {
            let pem = fs::read(path)
                .map_err(|_| Error::local("Could not read the configured system trust bundle"))?;
            reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| Error::local("Could not parse the configured system trust bundle"))?
        } else {
            Vec::new()
        };
        let client = builder
            .tls_certs_merge(roots.clone())
            .build()
            .map_err(|_| Error::local("Could not initialize the HTTPS connection"))?;
        let bulk = bulk::Transport::new(roots)?;
        Ok(Self {
            client,
            bulk,
            origin,
        })
    }

    pub(crate) fn http(&self) -> &HttpClient {
        &self.client
    }

    fn builder(&self, method: Method, path: &str) -> reqwest::blocking::RequestBuilder {
        self.client
            .request(method, format!("{}/api/v2{path}", self.origin))
    }

    pub fn request(&self, method: Method, path: &str, token: &str) -> Request {
        Request {
            builder: self.builder(method, path).bearer_auth(token),
            bulk: self.bulk.clone(),
            worker: None,
            authority: None,
            collection_deadline: None,
            stopped: None,
            user: None,
        }
    }

    pub(crate) fn user_request(&self, method: Method, path: &str, user: Arc<Active>) -> Request {
        Request {
            builder: self.builder(method, path),
            bulk: self.bulk.clone(),
            worker: None,
            authority: None,
            collection_deadline: None,
            stopped: None,
            user: Some(user),
        }
    }
}

pub struct Request {
    builder: reqwest::blocking::RequestBuilder,
    bulk: bulk::Transport,
    worker: Option<TransferAuthority>,
    authority: Option<Validity>,
    collection_deadline: Option<Instant>,
    stopped: Option<Arc<AtomicBool>>,
    user: Option<Arc<Active>>,
}

impl Request {
    pub(crate) fn for_worker(mut self, worker: TransferAuthority) -> Self {
        self.worker = Some(worker);
        self
    }

    pub fn authorize_until(mut self, validity: Validity) -> Self {
        self.authority = Some(validity);
        self
    }

    pub fn lease(mut self, id: &str) -> Self {
        self.builder = self.builder.header("X-Lease-Id", id);
        self
    }

    pub fn key(mut self, id: &str) -> Self {
        self.builder = self.builder.header("Idempotency-Key", id);
        self
    }

    pub(crate) fn upload_part(mut self, bytes: Bytes, digest: &str) -> Result<Value> {
        self.builder = self
            .builder
            .header("X-Part-SHA256", digest)
            .header("Content-Type", "application/octet-stream");
        self.transfer_json_bounded(&[200], JSON_LIMIT, Some(bytes))
    }

    pub(crate) fn range(mut self, start: u64, end: u64) -> Self {
        self.builder = self.builder.header("Range", format!("bytes={start}-{end}"));
        self
    }

    pub fn value(mut self, body: &Value) -> Result<Self> {
        self.builder = self
            .builder
            .header("Content-Type", "application/json")
            .body(canonical(body)?);
        Ok(self)
    }

    pub fn timeout(mut self, duration: Duration) -> Self {
        self.builder = self.builder.timeout(duration);
        self
    }

    pub(crate) fn collection_until(mut self, deadline: Instant) -> Self {
        self.collection_deadline = Some(deadline);
        self
    }

    pub(crate) fn interruptible(mut self, stopped: &Arc<AtomicBool>) -> Self {
        self.stopped = Some(Arc::clone(stopped));
        self
    }

    fn send_response(self) -> Result<Response> {
        let collection = self.collection_deadline;
        let send = |builder: reqwest::blocking::RequestBuilder| {
            let builder = if let Some(deadline) = collection {
                builder.timeout(collection_remaining(deadline)?.min(REQUEST_TIMEOUT))
            } else {
                builder
            };
            builder.send().map_err(|_| Error::network())
        };
        self.send_authorized(false, send, Response::status)
    }

    fn send_authorized<R>(
        self,
        bulk: bool,
        send: impl Fn(reqwest::blocking::RequestBuilder) -> Result<R>,
        status: impl Fn(&R) -> StatusCode,
    ) -> Result<R> {
        let collection = self.collection_deadline;
        check_collection_deadline(collection)?;
        if let Some(authority) = self.authority {
            authority.check()?;
        }
        if let Some(worker) = self.worker {
            worker.check()?;
            let retry = self.builder.try_clone().ok_or_else(Error::network)?;
            let response = send(self.builder)?;
            if status(&response) == StatusCode::UNAUTHORIZED {
                let (client, request) = retry.build_split();
                let mut request = request.map_err(|_| Error::network())?;
                let mut updated = HeaderValue::try_from(format!("Bearer {}", worker.bearer()?))
                    .map_err(|_| Error::local("The worker credential has invalid framing"))?;
                if request
                    .headers()
                    .get(AUTHORIZATION)
                    .is_some_and(|sent| sent != updated)
                {
                    updated.set_sensitive(true);
                    request.headers_mut().insert(AUTHORIZATION, updated);
                    drop(response);
                    worker.check()?;
                    return send(reqwest::blocking::RequestBuilder::from_parts(
                        client, request,
                    ));
                }
            }
            return Ok(response);
        }
        if let Some(user) = self.user {
            let active = AtomicBool::new(false);
            let stopped = self.stopped.as_deref().unwrap_or(&active);
            let auth_deadline = || match collection {
                Some(end) => Deadline::Monotonic(end.min(Instant::now() + REQUEST_TIMEOUT)),
                None => Deadline::Authority(
                    self.authority
                        .unwrap_or_else(|| Validity::budget(REQUEST_TIMEOUT)),
                ),
            };
            let deadline = auth_deadline();
            let access = user
                .bearer(None, deadline, stopped)
                .map_err(Error::before_operation)?;
            let first = self.builder.try_clone().ok_or_else(Error::network)?;
            deadline.remaining()?;
            let response = send(first.bearer_auth(&access))?;
            if status(&response) == StatusCode::UNAUTHORIZED {
                drop(response);
                check_collection_deadline(collection)?;
                // A healthy bulk request can outlast the first authorization attempt's cap.
                let deadline = if bulk { auth_deadline() } else { deadline };
                let renewed = user
                    .bearer(Some(&access), deadline, stopped)
                    .map_err(Error::before_operation)?;
                deadline.remaining()?;
                return send(self.builder.bearer_auth(renewed));
            }
            return Ok(response);
        }
        send(self.builder)
    }

    pub(crate) fn download(self) -> Result<BulkResponse> {
        self.send_bulk(&[200, 206], None)
    }

    pub(crate) fn collection_observation(self, max: usize) -> Result<Value> {
        self.transfer_json_bounded(&[200], max, None)
    }

    pub(crate) fn transfer_json(self, statuses: &[u16]) -> Result<Value> {
        self.transfer_json_bounded(statuses, JSON_LIMIT, None)
    }

    fn transfer_json_bounded(
        self,
        statuses: &[u16],
        max: usize,
        bytes: Option<Bytes>,
    ) -> Result<Value> {
        self.transfer_json_response(statuses, max, bytes)
            .map(|(_, body)| body)
    }

    pub(crate) fn transfer_status_json(
        self,
        statuses: &[u16],
        max: usize,
    ) -> Result<(StatusCode, Value)> {
        self.transfer_json_response(statuses, max, None)
    }

    fn transfer_json_response(
        self,
        statuses: &[u16],
        max: usize,
        bytes: Option<Bytes>,
    ) -> Result<(StatusCode, Value)> {
        let deadline = self.collection_deadline;
        let response = self.send_bulk(statuses, bytes)?;
        let status = response.status();
        let body = read_bulk_json(response, max);
        check_collection_deadline(deadline)?;
        Ok((status, body?))
    }

    fn send_bulk(self, statuses: &[u16], bytes: Option<Bytes>) -> Result<BulkResponse> {
        let deadline = self.collection_deadline;
        let transport = self.bulk.clone();
        let worker = self.worker.clone();
        let stopped = self.stopped.clone();
        let response = self.send_authorized(
            true,
            |request| {
                transport.send(
                    request,
                    bytes.clone(),
                    deadline,
                    worker.clone(),
                    stopped.clone(),
                )
            },
            BulkResponse::status,
        );
        check_collection_deadline(deadline)?;
        let response = response?;
        let status = response.status();
        if statuses.contains(&status.as_u16()) {
            return Ok(response);
        }
        let retry_after = retry_after(response.headers());
        let body = read_bulk_json(response, JSON_LIMIT);
        check_collection_deadline(deadline)?;
        if let Some(worker) = worker {
            worker.check()?;
        }
        let body = match body {
            Ok(body) => body,
            Err(error) if error.status == 2 => Value::Null,
            Err(mut error) => {
                error.retry_after = retry_after;
                return Err(error);
            }
        };
        let mut error = Error::service(status.as_u16(), &body["error"]);
        error.retry_after = retry_after;
        Err(error)
    }

    pub fn send(self, statuses: &[u16]) -> Result<Response> {
        let collection = self.collection_deadline;
        let response = self.send_response();
        collection.map(collection_remaining).transpose()?;
        let response = response?;
        let status = response.status().as_u16();
        if statuses.contains(&status) {
            return Ok(response);
        }
        let retry_after = retry_after(response.headers());
        let body = read_json(response).unwrap_or(Value::Null);
        collection.map(collection_remaining).transpose()?;
        let mut error = Error::service(status, &body["error"]);
        error.retry_after = retry_after;
        Err(error)
    }

    pub fn json(self, statuses: &[u16]) -> Result<Value> {
        self.json_bounded(statuses, JSON_LIMIT)
    }

    pub fn json_bounded(self, statuses: &[u16], max: usize) -> Result<Value> {
        if self.worker.is_some() {
            return self.transfer_json_bounded(statuses, max, None);
        }
        let collection = self.collection_deadline;
        let body = read_json_bounded(self.send(statuses)?, max);
        collection.map(collection_remaining).transpose()?;
        body
    }
}

pub(crate) fn collection_remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(collection_expired)
}

pub(crate) fn collection_expired() -> Error {
    Error::new(
        3,
        "collection_deadline",
        "The collection wait budget has expired",
    )
}

pub(crate) fn check_collection_deadline(deadline: Option<Instant>) -> Result<()> {
    deadline.map(collection_remaining).transpose().map(|_| ())
}

pub(crate) struct InterruptibleRequest<T> {
    stopped: Arc<AtomicBool>,
    requests: mpsc::SyncSender<T>,
    replies: mpsc::Receiver<Result<Value>>,
    message: &'static str,
}

impl<T: Send + 'static> InterruptibleRequest<T> {
    pub(crate) fn open(
        message: &'static str,
        perform: impl Fn(T, &AtomicBool) -> Result<Value> + Send + 'static,
    ) -> Result<Self> {
        let stopped = Arc::new(AtomicBool::new(false));
        signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&stopped))?;
        let background = Arc::clone(&stopped);
        let (requests, next) = mpsc::sync_channel(1);
        let (send, replies) = mpsc::sync_channel(1);
        // The HTTPS thread never owns local records or command output.
        thread::Builder::new().spawn(move || {
            while let Ok(request) = next.recv() {
                if send.send(perform(request, &background)).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            stopped,
            requests,
            replies,
            message,
        })
    }

    pub(crate) fn check(&self) -> Result<()> {
        check_interrupt(&self.stopped, self.message)
    }

    pub(crate) fn request(&self, request: T) -> Result<Value> {
        self.check()?;
        self.requests.send(request).map_err(|_| Error::network())?;
        loop {
            self.check()?;
            match self.replies.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => {
                    self.check()?;
                    return result;
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(Error::network()),
            }
        }
    }
}

pub(crate) fn check_interrupt(stopped: &AtomicBool, message: &'static str) -> Result<()> {
    if stopped.load(Ordering::Acquire) {
        Err(Error::new(130, "interrupted", message))
    } else {
        Ok(())
    }
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .map(|value| Duration::from_secs(value.parse().unwrap_or(u64::MAX)))
}

pub fn read_json(response: Response) -> Result<Value> {
    read_json_bounded(response, JSON_LIMIT)
}

fn read_json_bounded(response: Response, max: usize) -> Result<Value> {
    if response.status() == StatusCode::NO_CONTENT {
        return Ok(Value::Null);
    }
    let mut body = Vec::new();
    response
        .take(max as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| Error::network())?;
    if body.len() > max {
        return Err(Error::invalid(
            "Service response exceeds the supported size",
        ));
    }
    decode(&body)
}

fn read_bulk_json(mut response: BulkResponse, max: usize) -> Result<Value> {
    if response.status() == StatusCode::NO_CONTENT {
        return Ok(Value::Null);
    }
    let mut body = Vec::new();
    let mut buffer = [0; 8 * 1024];
    while body.len() <= max {
        let next = buffer.len().min(max + 1 - body.len());
        let read = response.read_into(&mut buffer[..next])?;
        if read == 0 {
            return decode(&body);
        }
        body.extend_from_slice(&buffer[..read]);
    }
    Err(Error::invalid(
        "Service response exceeds the supported size",
    ))
}

pub fn with_cursor(path: &str, cursor: &str) -> Result<String> {
    if cursor.is_empty() || cursor.len() > 2048 {
        return Err(Error::invalid("Invalid continuation cursor"));
    }
    let mut url = Url::parse(&format!("https://example.invalid{path}"))
        .map_err(|_| Error::invalid("Invalid cursor route"))?;
    url.query_pairs_mut().append_pair("cursor", cursor);
    Ok(format!(
        "{}?{}",
        url.path(),
        url.query().unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn a_rotated_worker_bearer_replays_the_same_transfer_once() {
        use std::cell::Cell;

        for rotated in [false, true] {
            let worker = TransferAuthority::fixture(
                "initial",
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicBool::new(false)),
            );
            let original = serde_json::json!({"size": 7, "sha256": "fixture"});
            let encoded = canonical(&original).unwrap();
            let request = Request {
                builder: HttpClient::new()
                    .post("https://example.invalid/api/v2/uploads")
                    .bearer_auth("initial"),
                bulk: bulk::Transport::new(Vec::new()).unwrap(),
                worker: Some(worker.clone()),
                authority: None,
                collection_deadline: None,
                stopped: None,
                user: None,
            }
            .lease("original-lease")
            .key("original-key")
            .value(&original)
            .unwrap();
            let attempts = Cell::new(0);
            let status = request
                .send_authorized(
                    false,
                    |builder| {
                        let request = builder.build().unwrap();
                        let attempt = attempts.get();
                        attempts.set(attempt + 1);
                        assert_eq!(request.headers().get_all(AUTHORIZATION).iter().count(), 1);
                        assert_eq!(
                            request.headers()[AUTHORIZATION],
                            if attempt == 0 {
                                "Bearer initial"
                            } else {
                                "Bearer replacement"
                            }
                        );
                        assert_eq!(request.headers()["x-lease-id"], "original-lease");
                        assert_eq!(request.headers()["idempotency-key"], "original-key");
                        assert_eq!(request.body().unwrap().as_bytes(), Some(encoded.as_slice()));
                        if attempt == 0 && rotated {
                            worker.replace_fixture_bearer("replacement");
                        }
                        Ok(StatusCode::UNAUTHORIZED)
                    },
                    |status| *status,
                )
                .unwrap();
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(attempts.get(), if rotated { 2 } else { 1 });
        }
    }

    #[test]
    fn preflight_denial_preserves_request_id_without_rejecting_the_operation() {
        let id = "550e8400-e29b-41d4-a716-446655440000";
        let reply = serde_json::json!({"code": "forbidden", "retryable": false,"request_id": id});
        let rejection = Error::service(403, &reply);
        assert!(rejection.rejects_operation());
        let preflight = rejection.before_operation();
        assert!(!preflight.rejects_operation());
        assert_eq!(preflight.request_id.as_deref(), Some(id));
        let expiry = Error::service(
            410,
            &serde_json::json!({"code": "key_expired", "request_id": id}),
        );
        assert!(expiry.rejects_operation());
        assert!(!Error::network().rejects_operation());
    }

    #[test]
    fn collection_deadline_applies_to_the_response_body() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (headers, received) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{")
                    .unwrap();
                headers.send(()).unwrap();
                let _ = blocked.recv_timeout(Duration::from_secs(2));
            });
            let start = Instant::now();
            let request = Request {
                builder: HttpClient::builder().no_proxy().build().unwrap().get(url),
                bulk: bulk::Transport::new(Vec::new()).unwrap(),
                worker: None,
                authority: None,
                collection_deadline: None,
                stopped: None,
                user: None,
            };
            let result = request
                .collection_until(start + Duration::from_millis(500))
                .json(&[200]);
            let elapsed = start.elapsed();
            release.send(()).unwrap();
            assert!(received.try_recv().is_ok());
            assert!(elapsed < Duration::from_secs(2));
            let error = result.unwrap_err();
            assert_eq!(error.code, "collection_deadline");
            assert_eq!(error.status, 3);
        });
    }

    #[test]
    fn retry_after_reads_integer_seconds_and_saturates_large_intervals() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("2"));
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(2)));
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("18446744073709551616"),
        );
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(u64::MAX)));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("+3"));
        assert_eq!(retry_after(&headers), None);
    }
}
