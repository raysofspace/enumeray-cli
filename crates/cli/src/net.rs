use crate::local::{self, Dir, JSON_LIMIT, canonical, decode, required_id, required_string};
use crate::worker_session::Validity;
use crate::{Error, Result};
use reqwest::blocking::{Client as HttpClient, Response};
use reqwest::{Method, Url, redirect::Policy};
use serde::Deserialize;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{env, fs};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u32,
    service: String,
    issuer: String,
    client_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    service: String,
    issuer: String,
    user_id: String,
    email: String,
    access_token: String,
}

pub struct Session {
    pub transport: Transport,
    pub issuer: String,
    pub client_id: String,
    pub user_id: String,
    pub email: String,
    pub bearer: String,
    pub state_dir: PathBuf,
}

pub fn load_session() -> Result<Session> {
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
    let stored = keyring(&origin)?;
    let credential: Credential = serde_json::from_value(decode(&stored)?)
        .map_err(|_| Error::local("The account in the credential store is invalid"))?;
    if credential.service != origin
        || credential.issuer != config.issuer
        || !local::uuid(&credential.user_id)
        || !bearer_valid(&credential.access_token)
    {
        return Err(Error::local(
            "The stored account does not match the configured deployment",
        ));
    }
    let transport = Transport::new(origin)?;
    let session = Session {
        transport,
        issuer: config.issuer,
        client_id: config.client_id,
        user_id: credential.user_id,
        email: credential.email,
        bearer: credential.access_token,
        state_dir: xdg_dir("XDG_STATE_HOME", ".local/state")?.join("enumeray"),
    };
    Ok(session)
}

impl Session {
    pub fn verify(&self) -> Result<()> {
        let account = self.request(Method::GET, "/me").json(&[200])?;
        if required_id(&account, "user_id")? != self.user_id
            || required_string(&account, "email")? != self.email
        {
            return Err(Error::local(
                "The authenticated account differs from the credential store",
            ));
        }
        Ok(())
    }

    pub fn request(&self, method: Method, path: &str) -> Request {
        self.transport.request(method, path, &self.bearer)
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

fn trusted_url(setting: &str) -> Result<Url> {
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
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::invalid("Invalid HTTPS configuration URL"));
    }
    Ok(url)
}

fn keyring(origin: &str) -> Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Command::new("secret-tool");
        command.args(["lookup", "service", "enumeray-v2", "origin", origin]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("/usr/bin/security");
        command.args([
            "find-generic-password",
            "-s",
            "enumeray-v2",
            "-a",
            origin,
            "-w",
        ]);
        command
    };
    let unavailable = || {
        Error::local(
            "Could not read the active account from the OS credential store. Configure your credential store and sign in.",
        )
    };
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| unavailable())?;
    if !output.status.success() || output.stdout.len() > JSON_LIMIT || output.stdout.is_empty() {
        return Err(unavailable());
    }
    Ok(output.stdout)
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
    pub origin: String,
}

impl Transport {
    fn new(origin: String) -> Result<Self> {
        let mut builder = HttpClient::builder()
            .https_only(true)
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30));
        if let Some(path) = env::var_os("SSL_CERT_FILE") {
            let pem = fs::read(path)
                .map_err(|_| Error::local("Could not read the configured system trust bundle"))?;
            let roots = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| Error::local("Could not parse the configured system trust bundle"))?;
            builder = builder.tls_certs_merge(roots);
        }
        let client = builder
            .build()
            .map_err(|_| Error::local("Could not initialize the HTTPS connection"))?;
        Ok(Self { client, origin })
    }

    pub fn request(&self, method: Method, path: &str, token: &str) -> Request {
        let url = format!("{}/api/v2{path}", self.origin);
        let builder = self.client.request(method, url).bearer_auth(token);
        Request {
            builder,
            authority: None,
        }
    }
}

pub struct Request {
    builder: reqwest::blocking::RequestBuilder,
    authority: Option<Validity>,
}

impl Request {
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

    pub fn part(mut self, bytes: Vec<u8>, digest: &str) -> Self {
        self.builder = self
            .builder
            .header("X-Part-SHA256", digest)
            .header("Content-Type", "application/octet-stream")
            .body(bytes);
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

    pub fn send(self, statuses: &[u16]) -> Result<Response> {
        if let Some(authority) = self.authority {
            authority.check()?;
        }
        let response = self.builder.send().map_err(|_| Error::network())?;
        let status = response.status().as_u16();
        if statuses.contains(&status) {
            return Ok(response);
        }
        let body = read_json(response).unwrap_or(Value::Null);
        Err(Error::service(status, &body["error"]))
    }

    pub fn json(self, statuses: &[u16]) -> Result<Value> {
        read_json(self.send(statuses)?)
    }
}

pub fn read_json(response: Response) -> Result<Value> {
    if response.status().as_u16() == 204 {
        return Ok(Value::Null);
    }
    let mut body = Vec::new();
    response
        .take(JSON_LIMIT as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| Error::network())?;
    if body.len() > JSON_LIMIT {
        return Err(Error::invalid(
            "Service response exceeds the supported size",
        ));
    }
    decode(&body)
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
