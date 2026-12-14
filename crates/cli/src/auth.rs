use crate::auth_store;
use crate::local::{self, decode, required_id, required_string};
use crate::net::{self, Transport, bearer_valid, https_url, read_json};
use crate::worker_session::Validity;
use crate::{Error, Result};
use jsonwebtoken::dangerous::insecure_decode;
use jsonwebtoken::jwk::{JwkSet, KeyOperations, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode as decode_token, decode_header};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const SCOPES: &str = "openid email offline_access shares:read shares:manage runs:read runs:write";
const SIGN_IN: &str =
    "Could not renew the saved session. Check your verified email and sign in again.";
const SESSION_BUDGET: Duration = Duration::from_secs(30);
const STORE_BUDGET: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub(crate) enum Deadline {
    Authority(Validity),
    Monotonic(Instant),
}

impl Deadline {
    fn budget(duration: Duration) -> Self {
        Self::Authority(Validity::budget(duration))
    }

    pub(crate) fn remaining(self) -> Result<Duration> {
        match self {
            Self::Authority(validity) => validity.remaining(),
            Self::Monotonic(until) => until
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or_else(Error::network),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Login,
    Status,
    Logout,
}

impl Action {
    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Login => "auth login",
            Self::Status => "auth status",
            Self::Logout => "auth logout",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Deployment {
    pub transport: Transport,
    pub issuer: String,
    pub client_id: String,
    pub state_dir: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    service: String,
    issuer: String,
    user_id: String,
    email: String,
    access_token: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    sync_pending: bool,
}

impl Credential {
    fn expired(&self) -> bool {
        self.expires_at.is_some_and(|expiry| expiry <= now())
    }

    fn parse(bytes: &[u8], deployment: &Deployment) -> Result<Self> {
        let credential: Self = serde_json::from_value(decode(bytes)?)
            .map_err(|_| Error::local("The account in the credential store is invalid"))?;
        let refreshable = match (
            &credential.subject,
            &credential.refresh_token,
            credential.expires_at,
        ) {
            (None, None, None) => !credential.sync_pending,
            (Some(subject), Some(refresh), Some(_)) => {
                valid_subject(subject) && valid_refresh(refresh)
            }
            _ => false,
        };
        if credential.service != deployment.transport.origin
            || credential.issuer != deployment.issuer
            || !local::uuid(&credential.user_id)
            || !bearer_valid(&credential.access_token)
            || !refreshable
        {
            return Err(Error::local(
                "The stored account does not match the configured deployment. Sign in again.",
            ));
        }
        Ok(credential)
    }

    fn load(
        deployment: &Deployment,
        deadline: Deadline,
        stopped: &AtomicBool,
    ) -> Result<Option<Self>> {
        auth_store::lookup(&deployment.transport.origin, deadline, stopped)?
            .map(|bytes| Self::parse(&bytes, deployment))
            .transpose()
    }

    fn save(&self, deadline: Deadline, stopped: &AtomicBool) -> Result<()> {
        let bytes = serde_json::to_vec(self).map_err(|_| auth_store::unavailable())?;
        auth_store::save(&self.service, &bytes, deadline, stopped)
    }
}

pub(crate) struct Active {
    pub deployment: Deployment,
    credential: Mutex<Credential>,
}

impl Active {
    pub(crate) fn open(
        deployment: Deployment,
        deadline: Validity,
        stopped: &AtomicBool,
    ) -> Result<Option<Arc<Self>>> {
        let credential = Credential::load(&deployment, Deadline::Authority(deadline), stopped)?;
        Ok(credential.map(|credential| {
            Arc::new(Self {
                deployment,
                credential: Mutex::new(credential),
            })
        }))
    }

    pub(crate) fn user_id(&self) -> Result<String> {
        Ok(self
            .credential
            .lock()
            .map_err(|_| auth_store::unavailable())?
            .user_id
            .clone())
    }

    pub(crate) fn confirm_account(&self, account: &Value) -> Result<()> {
        let credential = self
            .credential
            .lock()
            .map_err(|_| auth_store::unavailable())?;
        if required_id(account, "user_id")? != credential.user_id
            || required_string(account, "email")? != credential.email
        {
            return Err(Error::local(
                "The authenticated account differs from the credential store",
            ));
        }
        Ok(())
    }

    pub(crate) fn has_bearer(&self, token: &str) -> Result<bool> {
        Ok(self
            .credential
            .lock()
            .map_err(|_| auth_store::unavailable())?
            .access_token
            == token)
    }

    pub(crate) fn bearer(
        &self,
        rejected: Option<&str>,
        deadline: Deadline,
        stopped: &AtomicBool,
    ) -> Result<String> {
        let mut cached = self
            .credential
            .lock()
            .map_err(|_| auth_store::unavailable())?;
        if !cached.sync_pending && !cached.expired() && rejected != Some(&cached.access_token) {
            return Ok(cached.access_token.clone());
        }
        let _guard = auth_store::lock(&cached.service, deadline, stopped)?;
        let mut current = Credential::load(&self.deployment, deadline, stopped)?
            .ok_or_else(|| Error::local(SIGN_IN))?;
        if current.user_id != cached.user_id || current.subject != cached.subject {
            return Err(Error::local(
                "The signed-in account changed. Sign in as the account required by this operation.",
            ));
        }
        if current.sync_pending {
            let claims = profiled_claims(&self.deployment, &current.access_token)
                .map_err(|_| Error::local(SIGN_IN))?;
            if Some(&claims.sub) != current.subject.as_ref()
                || Some(claims.exp) != current.expires_at
            {
                return Err(Error::local(SIGN_IN));
            }
        }
        let mut verified_signature = false;
        if current.expired() || rejected == Some(&current.access_token) {
            let refreshed =
                refresh(&self.deployment, &current, deadline).map_err(|_| Error::local(SIGN_IN))?;
            verified_signature = refreshed.signature_verified;
            current.access_token = refreshed.access_token;
            current.refresh_token = Some(refreshed.refresh_token);
            current.expires_at = Some(refreshed.expires_at);
            current.sync_pending = true;
            // Commit the new pair even if the caller interrupted the request after the issuer rotated it.
            current.save(Deadline::budget(STORE_BUDGET), &AtomicBool::new(false))?;
        }
        if current.sync_pending {
            if !verified_signature {
                require_running(stopped)?;
                verify_pending(&self.deployment, &current.access_token, deadline)
                    .map_err(|_| Error::local(SIGN_IN))?;
            }
            let account = synchronize(&self.deployment, &current.access_token, deadline, stopped)
                .map_err(recovery_message)?;
            if required_id(&account, "user_id")? != current.user_id {
                return Err(Error::local(
                    "The refreshed session returned a different account. Sign in again.",
                ));
            }
            current.email = required_string(&account, "email")?.to_owned();
            current.sync_pending = false;
            current.save(Deadline::budget(STORE_BUDGET), &AtomicBool::new(false))?;
        }
        *cached = current;
        Ok(cached.access_token.clone())
    }
}

pub(crate) fn execute(action: Action) -> Result<Value> {
    let deployment = net::load_deployment()?;
    match action {
        Action::Login => login(&deployment),
        Action::Status => {
            let Some(active) = Active::open(
                deployment.clone(),
                Validity::budget(STORE_BUDGET),
                &AtomicBool::new(false),
            )?
            else {
                return Ok(json!({"service": deployment.transport.origin, "signed_in": false}));
            };
            let account = deployment
                .transport
                .user_request(Method::GET, "/me", Arc::clone(&active))
                .json(&[200])?;
            active.confirm_account(&account)?;
            Ok(signed_in_data(&deployment, &account))
        }
        Action::Logout => logout(&deployment),
    }
}

fn signed_in_data(deployment: &Deployment, account: &Value) -> Value {
    json!({"service": deployment.transport.origin, "signed_in": true, "user_id": account["user_id"], "email": account["email"]})
}

#[derive(Deserialize)]
struct Metadata {
    issuer: String,
    jwks_uri: String,
    device_authorization_endpoint: Option<String>,
    token_endpoint: String,
    revocation_endpoint: Option<String>,
}

fn metadata(deployment: &Deployment, deadline: Deadline) -> Result<Metadata> {
    let url = format!(
        "{}/.well-known/openid-configuration",
        deployment.issuer.trim_end_matches('/')
    );
    let response = deployment
        .transport
        .http()
        .get(url)
        .timeout(deadline.remaining()?)
        .send()
        .map_err(|_| Error::network())?;
    if !response.status().is_success() {
        return Err(Error::local(
            "Could not discover the configured sign-in issuer",
        ));
    }
    let metadata: Metadata = serde_json::from_value(read_json(response)?)
        .map_err(|_| Error::local("The sign-in issuer returned invalid metadata"))?;
    if metadata.issuer != deployment.issuer {
        return Err(Error::local(
            "The sign-in issuer does not match the configured deployment",
        ));
    }
    Ok(metadata)
}

fn post(
    deployment: &Deployment,
    url: &Url,
    fields: &[(&str, &str)],
    deadline: Deadline,
) -> Result<(u16, Value)> {
    let response = deployment
        .transport
        .http()
        .post(url.clone())
        .timeout(deadline.remaining()?)
        .form(fields)
        .send()
        .map_err(|_| Error::network())?;
    let status = response.status().as_u16();
    Ok((status, read_json(response).unwrap_or(Value::Null)))
}

fn keys(deployment: &Deployment, metadata: &Metadata, deadline: Deadline) -> Result<JwkSet> {
    let url = https_url(&metadata.jwks_uri)?;
    let response = deployment
        .transport
        .http()
        .get(url)
        .timeout(deadline.remaining()?)
        .send()
        .map_err(|_| Error::network())?;
    if !response.status().is_success() {
        return Err(Error::local(
            "Could not read the configured issuer's token verification keys",
        ));
    }
    let keys: JwkSet = serde_json::from_value(read_json(response)?)
        .map_err(|_| Error::local("The issuer returned invalid token verification keys"))?;
    if keys.keys.is_empty() || keys.keys.len() > 64 {
        return Err(Error::local(
            "The issuer returned invalid token verification keys",
        ));
    }
    Ok(keys)
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: Value,
    client_id: String,
    email: String,
    email_verified: bool,
    iat: u64,
    nbf: Option<u64>,
    exp: u64,
    jti: String,
    scope: String,
}

struct TokenPair {
    access_token: String,
    refresh_token: String,
    subject: String,
    expires_at: u64,
    signature_verified: bool,
}

fn invalid_token() -> Error {
    Error::local("The issuer returned an invalid verified access session. Sign in again.")
}

fn valid_subject(subject: &str) -> bool {
    !subject.is_empty() && subject.len() <= 255 && !subject.contains('\0')
}

fn valid_refresh(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 8192
        && token.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn pair(deployment: &Deployment, keys: &JwkSet, reply: &Value) -> Result<TokenPair> {
    let token = reply["access_token"]
        .as_str()
        .filter(|value| bearer_valid(value))
        .ok_or_else(invalid_token)?;
    let refresh_token = reply["refresh_token"]
        .as_str()
        .filter(|value| valid_refresh(value))
        .ok_or_else(invalid_token)?;
    if !reply["token_type"]
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case("bearer"))
        || token == refresh_token
    {
        return Err(invalid_token());
    }
    let signature_verified = verify_signature(deployment, keys, token)?;
    let claims = profiled_claims(deployment, token)?;
    if claims.exp <= now() {
        return Err(invalid_token());
    }
    Ok(TokenPair {
        access_token: token.to_owned(),
        refresh_token: refresh_token.to_owned(),
        subject: claims.sub,
        expires_at: claims.exp,
        signature_verified,
    })
}

fn profiled_claims(deployment: &Deployment, token: &str) -> Result<Claims> {
    if !token
        .rsplit_once('.')
        .is_some_and(|(_, signature)| !signature.is_empty())
    {
        return Err(invalid_token());
    }
    // Check profile and identity before saving or resuming a protected pending item.
    // Signature verification is required separately before sending it to the service.
    let claims = insecure_decode::<Claims>(token)
        .map_err(|_| invalid_token())?
        .claims;
    let audience = deployment.transport.origin.as_str();
    if (claims.aud.as_str() != Some(audience)
        && !matches!(claims.aud.as_array().map(Vec::as_slice), Some([only]) if only.as_str() == Some(audience)))
        || claims.iss != deployment.issuer
        || claims.client_id != deployment.client_id
        || !valid_subject(&claims.sub)
        || !claims.email_verified
        || crate::access::mailbox(&claims.email).is_err()
        || claims.iat > now()
        || claims.nbf.is_some_and(|not_before| not_before > now())
        || claims.exp <= claims.iat
        || claims.jti.is_empty()
        || !claims.scope.split_ascii_whitespace().any(|scope| {
            matches!(
                scope,
                "shares:read" | "shares:manage" | "runs:read" | "runs:write"
            )
        })
    {
        return Err(invalid_token());
    }
    Ok(claims)
}

fn verify_signature(deployment: &Deployment, keys: &JwkSet, token: &str) -> Result<bool> {
    let header = decode_header(token).map_err(|_| invalid_token())?;
    if !matches!(header.typ.as_deref(), Some("at+jwt" | "application/at+jwt"))
        || !matches!(
            header.alg,
            Algorithm::RS256
                | Algorithm::RS384
                | Algorithm::RS512
                | Algorithm::PS256
                | Algorithm::PS384
                | Algorithm::PS512
                | Algorithm::ES256
                | Algorithm::ES384
                | Algorithm::EdDSA
        )
    {
        return Err(invalid_token());
    }
    let kid = header
        .kid
        .as_deref()
        .filter(|kid| !kid.is_empty() && kid.len() <= 256)
        .ok_or_else(invalid_token)?;
    let Some(key) = keys.find(kid) else {
        return Ok(false);
    };
    if key
        .common
        .public_key_use
        .as_ref()
        .is_some_and(|use_| *use_ != PublicKeyUse::Signature)
        || key
            .common
            .key_operations
            .as_ref()
            .is_some_and(|ops| !ops.contains(&KeyOperations::Verify))
        || key
            .common
            .key_algorithm
            .is_some_and(|algorithm| algorithm.to_string() != format!("{:?}", header.alg))
    {
        return Err(invalid_token());
    }
    let mut validation = Validation::new(header.alg);
    validation.set_audience(&[&deployment.transport.origin]);
    validation.set_issuer(&[&deployment.issuer]);
    validation.set_required_spec_claims(&["exp", "sub", "aud", "iss"]);
    validation.leeway = 0;
    validation.validate_nbf = true;
    let key = DecodingKey::from_jwk(key).map_err(|_| invalid_token())?;
    decode_token::<Value>(token, &key, &validation).map_err(|_| invalid_token())?;
    Ok(true)
}

fn verify_pending(deployment: &Deployment, token: &str, deadline: Deadline) -> Result<()> {
    let metadata = metadata(deployment, deadline)?;
    if !verify_signature(deployment, &keys(deployment, &metadata, deadline)?, token)? {
        return Err(invalid_token());
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default = "default_poll_interval")]
    interval: u64,
}

fn default_poll_interval() -> u64 {
    5
}

fn require_running(stopped: &AtomicBool) -> Result<()> {
    if stopped.load(Ordering::Acquire) {
        return Err(Error::new(130, "interrupted", "Sign-in interrupted"));
    }
    Ok(())
}

fn wait(interval: Duration, deadline: Validity, stopped: &AtomicBool) -> Result<()> {
    let next = Validity::budget(interval.min(deadline.remaining()?));
    while let Ok(remaining) = next.remaining() {
        require_running(stopped)?;
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
    require_running(stopped)?;
    deadline
        .check()
        .map_err(|_| Error::local("The sign-in code expired. Start sign-in again."))
}

fn synchronize(
    deployment: &Deployment,
    access_token: &str,
    deadline: Deadline,
    stopped: &AtomicBool,
) -> Result<Value> {
    for attempt in 0..3 {
        require_running(stopped)?;
        let result = deployment
            .transport
            .request(Method::PUT, "/me", access_token)
            .timeout(deadline.remaining()?)
            .json(&[200, 201]);
        match result {
            Err(error) if error.retryable() && attempt < 2 => continue,
            Err(error) if error.code == "forbidden" => return Err(recovery_message(error)),
            result => return result,
        }
    }
    unreachable!()
}

fn recovery_message(mut error: Error) -> Error {
    if error.status != 130 {
        error.message = SIGN_IN.into();
    }
    error
}

fn login(deployment: &Deployment) -> Result<Value> {
    let mut terminal = OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| Error::local("Open an interactive terminal to sign in"))?;
    let stopped = Arc::new(AtomicBool::new(false));
    let signal = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&stopped))?;
    let result = device_login(deployment, &mut terminal, &stopped);
    signal_hook::low_level::unregister(signal);
    if stopped.load(Ordering::Acquire) {
        require_running(&stopped)?;
    }
    result
}

fn device_login(
    deployment: &Deployment,
    terminal: &mut impl Write,
    stopped: &AtomicBool,
) -> Result<Value> {
    let origin = &deployment.transport.origin;
    auth_store::lookup(origin, Deadline::budget(STORE_BUDGET), stopped)?;
    let deadline = Deadline::budget(SESSION_BUDGET);
    let metadata = metadata(deployment, deadline)?;
    let device_endpoint = https_url(
        metadata
            .device_authorization_endpoint
            .as_deref()
            .ok_or_else(|| Error::local("The configured issuer does not provide device sign-in"))?,
    )?;
    let token_endpoint = https_url(&metadata.token_endpoint)?;
    require_running(stopped)?;
    let (status, body) = post(
        deployment,
        &device_endpoint,
        &[("client_id", &deployment.client_id), ("scope", SCOPES)],
        deadline,
    )?;
    if status != 200 {
        return Err(Error::local(
            "The configured issuer could not start device sign-in",
        ));
    }
    let code: DeviceCode = serde_json::from_value(body)
        .map_err(|_| Error::local("The issuer returned an invalid device code"))?;
    let verify = https_url(&code.verification_uri)?;
    if !bearer_valid(&code.device_code)
        || !bearer_valid(&code.user_code)
        || code.user_code.len() > 128
        || code.device_code == code.user_code
        || verify.as_str().contains(&code.device_code)
        || code.expires_in == 0
        || code.interval == 0
    {
        return Err(Error::local("The issuer returned an invalid device code"));
    }
    writeln!(terminal, "Open {verify} and enter code {}", code.user_code)?;
    terminal.flush()?;
    let window = Duration::from_secs(code.expires_in).min(Duration::from_nanos(u64::MAX));
    let deadline = Validity::budget(window);
    let mut interval = Duration::from_secs(code.interval);
    let tokens = loop {
        wait(interval, deadline, stopped)?;
        let reply = post(
            deployment,
            &token_endpoint,
            &[
                ("client_id", &deployment.client_id),
                ("grant_type", DEVICE_GRANT),
                ("device_code", &code.device_code),
            ],
            Deadline::Authority(deadline.earliest(Validity::budget(SESSION_BUDGET))),
        );
        require_running(stopped)?;
        let (status, body) = match reply {
            Err(error) if error.retryable() => {
                interval = interval.saturating_mul(2);
                continue;
            }
            reply => reply?,
        };
        if status == 200 {
            break pair(
                deployment,
                &keys(deployment, &metadata, Deadline::Authority(deadline))?,
                &body,
            )?;
        }
        match body["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval = interval.saturating_add(Duration::from_secs(5)),
            Some("access_denied") => return Err(Error::local("Device sign-in was denied")),
            Some("expired_token") => {
                return Err(Error::local(
                    "The sign-in code expired. Start sign-in again.",
                ));
            }
            _ => return Err(Error::local("The issuer could not complete device sign-in")),
        }
    };
    if !tokens.signature_verified {
        return Err(invalid_token());
    }
    let deadline = Deadline::budget(SESSION_BUDGET);
    let account = synchronize(deployment, &tokens.access_token, deadline, stopped)?;
    let credential = Credential {
        service: origin.clone(),
        issuer: deployment.issuer.clone(),
        user_id: required_id(&account, "user_id")?.to_owned(),
        email: required_string(&account, "email")?.to_owned(),
        access_token: tokens.access_token,
        subject: Some(tokens.subject),
        refresh_token: Some(tokens.refresh_token),
        expires_at: Some(tokens.expires_at),
        sync_pending: false,
    };
    let _guard = auth_store::lock(origin, deadline, stopped)?;
    credential.save(Deadline::budget(STORE_BUDGET), &AtomicBool::new(false))?;
    Ok(signed_in_data(deployment, &account))
}

fn refresh(deployment: &Deployment, current: &Credential, deadline: Deadline) -> Result<TokenPair> {
    let refresh = current.refresh_token.as_deref().ok_or_else(invalid_token)?;
    let metadata = metadata(deployment, deadline)?;
    let keys = keys(deployment, &metadata, deadline)?;
    let (status, body) = post(
        deployment,
        &https_url(&metadata.token_endpoint)?,
        &[
            ("client_id", &deployment.client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
        ],
        deadline,
    )?;
    if status != 200 {
        return Err(invalid_token());
    }
    let replacement = pair(deployment, &keys, &body)?;
    if Some(&replacement.subject) != current.subject.as_ref()
        || replacement.refresh_token == refresh
        || replacement.access_token == current.access_token
    {
        return Err(invalid_token());
    }
    Ok(replacement)
}

fn logout(deployment: &Deployment) -> Result<Value> {
    let origin = &deployment.transport.origin;
    let deadline = Deadline::budget(STORE_BUDGET);
    let stopped = AtomicBool::new(false);
    let guard = auth_store::lock(origin, deadline, &stopped)?;
    let bytes = auth_store::lookup(origin, deadline, &stopped)?;
    if bytes.is_some() {
        auth_store::clear(origin, deadline, &stopped)?;
    }
    drop(guard);
    let signed_out = json!({"service": origin, "signed_in": false});
    if let Some(bytes) = bytes
        && revoke(deployment, &bytes).is_err()
    {
        return Err(Error::local(
            "Signed out locally. The issuer could not revoke the previous session.",
        )
        .with_details(signed_out));
    }
    Ok(signed_out)
}

fn revoke(deployment: &Deployment, bytes: &[u8]) -> Result<()> {
    let credential = Credential::parse(bytes, deployment)?;
    let deadline = Deadline::budget(STORE_BUDGET);
    let metadata = metadata(deployment, deadline)?;
    let Some(endpoint) = metadata.revocation_endpoint else {
        return Ok(());
    };
    let (token, hint) = credential.refresh_token.as_deref().map_or(
        (credential.access_token.as_str(), "access_token"),
        |token| (token, "refresh_token"),
    );
    let (status, _) = post(
        deployment,
        &https_url(&endpoint)?,
        &[
            ("client_id", &deployment.client_id),
            ("token", token),
            ("token_type_hint", hint),
        ],
        deadline,
    )?;
    if status != 200 && status != 204 {
        return Err(Error::local(
            "The issuer did not revoke the previous session",
        ));
    }
    Ok(())
}
