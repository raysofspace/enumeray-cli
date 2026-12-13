use crate::local::{self, required_id, required_string};
use crate::net::{self, Request, Session, Transport};
use crate::{Error, Result};
use reqwest::Method;
use rustix::time::{ClockId, clock_gettime};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const LEASE_SECONDS: u64 = 60;
const CREDENTIAL_SECONDS: u64 = 15 * 60;
const ROTATION_MARGIN_SECONDS: u64 = 60;
const CLOCK_MARGIN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub struct Validity {
    monotonic_ns: u64,
    expires_at: OffsetDateTime,
}

impl Validity {
    fn confirmed(start: u64, lifetime: u64, observed: &Value) -> Result<Self> {
        let expires_at = OffsetDateTime::parse(required_string(observed, "expires_at")?, &Rfc3339)
            .map_err(|_| Error::local("The worker authorization has an invalid expiry"))?;
        let validity = Self::derive(
            start,
            lifetime,
            monotonic_ns(),
            OffsetDateTime::now_utc(),
            expires_at,
        );
        validity.check()?;
        Ok(validity)
    }

    fn derive(
        start: u64,
        lifetime: u64,
        observed: u64,
        utc: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Self {
        // A successful fresh acquisition or renewal commits after the request starts.
        // Use the earlier of that conservative lower bound and the server's UTC expiry.
        let from_start = start.saturating_add(nanos(Duration::from_secs(lifetime)));
        let wall_remaining = Duration::try_from(expires_at - utc).unwrap_or_default();
        let from_expiry = observed.saturating_add(nanos(wall_remaining));
        Self {
            monotonic_ns: from_start
                .min(from_expiry)
                .saturating_sub(nanos(CLOCK_MARGIN)),
            expires_at: expires_at - CLOCK_MARGIN,
        }
    }

    fn includes(&self, monotonic: u64, utc: OffsetDateTime) -> bool {
        monotonic < self.monotonic_ns && utc < self.expires_at
    }

    pub fn check(&self) -> Result<()> {
        if !self.includes(monotonic_ns(), OffsetDateTime::now_utc()) {
            return Err(Error::new(
                1,
                "stale_lease",
                "The last confirmed worker authority may have expired",
            ));
        }
        Ok(())
    }

    pub fn earliest(self, another: Self) -> Self {
        Self {
            monotonic_ns: self.monotonic_ns.min(another.monotonic_ns),
            expires_at: self.expires_at.min(another.expires_at),
        }
    }

    fn needs_replacement(&self) -> bool {
        !self.includes(
            monotonic_ns().saturating_add(nanos(Duration::from_secs(ROTATION_MARGIN_SECONDS))),
            OffsetDateTime::now_utc() + Duration::from_secs(ROTATION_MARGIN_SECONDS),
        )
    }

    pub fn local_arguments(self) -> [String; 2] {
        [
            self.monotonic_ns.to_string(),
            self.expires_at.unix_timestamp_nanos().to_string(),
        ]
    }

    pub fn from_local_arguments(mono: &str, wall: &str) -> Option<Self> {
        Some(Self {
            monotonic_ns: mono.parse().ok()?,
            expires_at: OffsetDateTime::from_unix_timestamp_nanos(wall.parse().ok()?).ok()?,
        })
    }
}

fn nanos(value: Duration) -> u64 {
    u64::try_from(value.as_nanos()).unwrap_or(u64::MAX)
}

fn monotonic_ns() -> u64 {
    #[cfg(target_os = "linux")]
    let clock = ClockId::Boottime;
    #[cfg(not(target_os = "linux"))]
    let clock = ClockId::Monotonic;
    let time = clock_gettime(clock);
    (time.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(time.tv_nsec as u64)
}

struct Credential {
    token: String,
    validity: Validity,
}

struct Authority {
    credential: Credential,
    lease: Option<Validity>,
}

#[derive(Clone)]
pub struct Worker {
    transport: Transport,
    owner_id: String,
    issuer: String,
    client_id: String,
    worker_id: String,
    share: String,
    pub lease: String,
    authority: Arc<Mutex<Authority>>,
}

impl Worker {
    pub fn issue(session: &Session, share: &str, worker_id: &str) -> Result<Self> {
        let credential = issue(&session.transport, &session.bearer, share, worker_id)?;
        Ok(Self {
            transport: session.transport.clone(),
            owner_id: session.user_id.clone(),
            issuer: session.issuer.clone(),
            client_id: session.client_id.clone(),
            worker_id: worker_id.to_owned(),
            share: share.to_owned(),
            lease: local::unique(),
            authority: Arc::new(Mutex::new(Authority {
                credential,
                lease: None,
            })),
        })
    }

    fn authority(&self) -> Result<MutexGuard<'_, Authority>> {
        self.authority
            .lock()
            .map_err(|_| Error::local("Could not read the worker's authorization state"))
    }

    fn combined(state: &Authority) -> Result<Validity> {
        let lease = state
            .lease
            .ok_or_else(|| Error::local("The worker has no confirmed lease"))?;
        let validity = lease.earliest(state.credential.validity);
        validity.check()?;
        Ok(validity)
    }

    pub fn validity(&self) -> Result<Validity> {
        Self::combined(&*self.authority()?)
    }

    pub fn request(&self, method: Method, path: &str) -> Result<Request> {
        let state = self.authority()?;
        let validity = Self::combined(&state)?;
        Ok(self
            .transport
            .request(method, path, &state.credential.token)
            .lease(&self.lease)
            .authorize_until(validity))
    }

    pub fn renew(&self, body: &Value) -> Result<Value> {
        let request = {
            let state = self.authority()?;
            let validity = if state.lease.is_some() {
                Self::combined(&state)?
            } else {
                state.credential.validity.check()?;
                state.credential.validity
            };
            self.transport
                .request(Method::PUT, "/worker/lease", &state.credential.token)
                .authorize_until(validity)
        };
        let start = monotonic_ns();
        let renewed = request
            .timeout(Duration::from_secs(8))
            .value(body)?
            .json(&[200])?;
        if required_id(&renewed, "lease_id")? != self.lease {
            return Err(Error::local(
                "The worker lease response changed its identity",
            ));
        }
        let validity = Validity::confirmed(start, LEASE_SECONDS, &renewed)?;
        let mut state = self.authority()?;
        if state
            .lease
            .is_none_or(|old| old.monotonic_ns < validity.monotonic_ns)
        {
            state.lease = Some(validity);
        }
        Ok(renewed)
    }

    pub fn renew_tick(&self) -> Result<()> {
        let replacement_due = self.authority()?.credential.validity.needs_replacement();
        if replacement_due {
            let owner = net::load_session()?;
            if owner.user_id != self.owner_id
                || owner.issuer != self.issuer
                || owner.client_id != self.client_id
                || owner.transport.origin != self.transport.origin
            {
                return Err(Error::local(
                    "The configured owner session changed during sharing",
                ));
            }
            owner.verify()?;
            let rotated = issue(&self.transport, &owner.bearer, &self.share, &self.worker_id)?;
            let mut state = self.authority()?;
            if state.credential.token == rotated.token {
                return Err(Error::local(
                    "The service did not replace the expiring worker credential",
                ));
            }
            state.credential = rotated;
        }
        self.renew(&json!({"lease_id": self.lease}))?;
        Ok(())
    }

    pub fn inspect(&self, path: &str) -> Result<Value> {
        self.request(Method::GET, path)?.json(&[200])
    }
}

fn issue(transport: &Transport, owner: &str, share: &str, actor: &str) -> Result<Credential> {
    let start = monotonic_ns();
    let credential = transport
        .request(Method::POST, &format!("/shares/{share}/workers"), owner)
        .timeout(Duration::from_secs(8))
        .value(&json!({"worker_id": actor}))?
        .json(&[201])?;
    let token = required_string(&credential, "access_token")?;
    if credential["worker_id"] != actor
        || credential["share"] != share
        || !net::bearer_valid(token)
        || token == owner
    {
        return Err(Error::local(
            "The issued worker credential has an invalid binding",
        ));
    }
    let validity = Validity::confirmed(start, CREDENTIAL_SECONDS, &credential)?;
    Ok(Credential {
        token: token.to_owned(),
        validity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_response_does_not_extend_original_request_horizon() {
        let utc = OffsetDateTime::UNIX_EPOCH + Duration::from_secs(1000);
        let start = nanos(Duration::from_secs(100));
        let observed = nanos(Duration::from_secs(165));
        // The wall clock alone could still suggest 20 seconds of authority.
        let expiry = utc + Duration::from_secs(20);
        let lease = Validity::derive(start, 60, observed, utc, expiry);
        assert_eq!(lease.monotonic_ns, nanos(Duration::from_secs(158)));
        assert!(!lease.includes(observed, utc));
    }

    #[test]
    fn service_expiry_can_shorten_but_never_extend_the_monotonic_horizon() {
        let utc = OffsetDateTime::UNIX_EPOCH + Duration::from_secs(1000);
        let start = nanos(Duration::from_secs(100));
        let observed = nanos(Duration::from_secs(102));
        let shut = utc + Duration::from_secs(4);
        let lease = Validity::derive(start, 60, observed, utc, shut);
        assert!(lease.includes(observed, utc));
        assert!(!lease.includes(nanos(Duration::from_secs(104)), utc));
        assert!(!lease.includes(observed, shut));
        let [mono, wall] = lease.local_arguments();
        assert_eq!(
            Validity::from_local_arguments(&mono, &wall)
                .unwrap()
                .monotonic_ns,
            lease.monotonic_ns
        );
    }
}
