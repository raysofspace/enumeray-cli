use crate::local::{self, required_id, required_string};
use crate::net::{self, Request, Session, Transport};
use crate::{Error, Result};
use reqwest::Method;
use rustix::time::{ClockId, clock_gettime};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const LEASE_SECONDS: u64 = 60;
const CREDENTIAL_SECONDS: u64 = 15 * 60;
const ROTATION_MARGIN_SECONDS: u64 = 60;
const CLOCK_MARGIN: Duration = Duration::from_secs(2);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const ROTATION_INTERVAL: Duration = Duration::from_secs(5);
const ROTATION_LIMIT: Duration = Duration::from_secs(8);
const ROTATION_REQUEST_LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub struct Validity {
    monotonic_ns: u64,
    expires_at: OffsetDateTime,
}

impl Validity {
    pub fn budget(duration: Duration) -> Self {
        Self {
            monotonic_ns: monotonic_ns().saturating_add(nanos(duration)),
            expires_at: OffsetDateTime::now_utc() + duration,
        }
    }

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
        self.remaining().map(|_| ())
    }

    pub fn remaining(&self) -> Result<Duration> {
        let monotonic = Duration::from_nanos(self.monotonic_ns.saturating_sub(monotonic_ns()));
        let wall =
            Duration::try_from(self.expires_at - OffsetDateTime::now_utc()).unwrap_or_default();
        let remaining = monotonic.min(wall);
        if remaining.is_zero() {
            return Err(Error::new(
                1,
                "stale_lease",
                "The last confirmed worker authority may have expired",
            ));
        }
        Ok(remaining)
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

    pub(crate) fn is_live_within(self, duration: Duration) -> bool {
        let limit = Self::budget(duration);
        self.monotonic_ns <= limit.monotonic_ns
            && self.expires_at <= limit.expires_at
            && self.check().is_ok()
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

impl Authority {
    fn validity(&self) -> Result<Validity> {
        let lease = self
            .lease
            .ok_or_else(|| Error::local("The worker has no confirmed lease"))?;
        let validity = lease.earliest(self.credential.validity);
        validity.check()?;
        Ok(validity)
    }
}

#[derive(Clone)]
pub(crate) struct TransferAuthority {
    state: Arc<Mutex<Authority>>,
    authority_live: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
}

impl TransferAuthority {
    pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(250);

    fn authority(&self) -> Result<MutexGuard<'_, Authority>> {
        self.state
            .lock()
            .map_err(|_| Error::local("Could not read the worker's authorization state"))
    }

    fn validity(&self) -> Result<Validity> {
        self.authority()?.validity()
    }

    fn check_flags(&self) -> Result<()> {
        if self.interrupted.load(Ordering::Acquire) {
            return Err(Error::new(130, "interrupted", "Sharing stopped"));
        }
        if !self.authority_live.load(Ordering::Acquire) {
            return Err(Error::new(
                1,
                "stale_lease",
                "The live worker lease could not be renewed",
            ));
        }
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.check_flags()?;
        self.validity().map(|_| ())
    }

    pub(crate) fn bearer(&self) -> Result<String> {
        self.check_flags()?;
        let state = self.authority()?;
        state.validity()?;
        Ok(state.credential.token.clone())
    }

    #[cfg(test)]
    pub(crate) fn fixture(
        token: &str,
        live: Arc<AtomicBool>,
        interrupted: Arc<AtomicBool>,
    ) -> Self {
        let valid = Validity::budget(Duration::from_secs(30));
        Self {
            state: Arc::new(Mutex::new(Authority {
                credential: Credential {
                    token: token.to_owned(),
                    validity: valid,
                },
                lease: Some(valid),
            })),
            authority_live: live,
            interrupted,
        }
    }

    #[cfg(test)]
    pub(crate) fn replace_fixture_bearer(&self, token: &str) {
        self.authority().unwrap().credential.token = token.to_owned();
    }
}

#[derive(Clone)]
pub struct Worker {
    transport: Transport,
    owner: Session,
    worker_id: String,
    share: String,
    pub lease: String,
    transfer: TransferAuthority,
}

impl Worker {
    pub fn issue(
        session: &Session,
        share: &str,
        worker_id: &str,
        authority_live: Arc<AtomicBool>,
        interrupted: Arc<AtomicBool>,
    ) -> Result<Self> {
        let credential = issue(
            session,
            share,
            worker_id,
            Validity::budget(Duration::from_secs(8)),
        )?;
        Ok(Self {
            transport: session.transport.clone(),
            owner: session.clone(),
            worker_id: worker_id.to_owned(),
            share: share.to_owned(),
            lease: local::unique(),
            transfer: TransferAuthority {
                state: Arc::new(Mutex::new(Authority {
                    credential,
                    lease: None,
                })),
                authority_live,
                interrupted,
            },
        })
    }

    fn authority(&self) -> Result<MutexGuard<'_, Authority>> {
        self.transfer.authority()
    }

    pub fn validity(&self) -> Result<Validity> {
        self.transfer.validity()
    }

    pub fn request(&self, method: Method, path: &str) -> Result<Request> {
        let state = self.authority()?;
        let validity = state.validity()?;
        Ok(self
            .transport
            .request(method, path, &state.credential.token)
            .lease(&self.lease)
            .authorize_until(validity))
    }

    pub(crate) fn transfer_authority(&self) -> &TransferAuthority {
        &self.transfer
    }

    pub(crate) fn transfer_request(&self, method: Method, path: &str) -> Result<Request> {
        self.transfer.check()?;
        Ok(self
            .request(method, path)?
            .for_worker(self.transfer.clone()))
    }

    pub fn renew(&self, body: &Value) -> Result<Value> {
        self.renew_lease(body, false)
    }

    pub(crate) fn begin_drain(&self) -> Result<Value> {
        let body = json!({"lease_id": self.lease, "draining": true});
        let lease = self.renew_lease(&body, true)?;
        if lease["ready"] != true || lease["draining"] != true {
            return Err(Error::local(
                "The service did not confirm the requested drain",
            ));
        }
        Ok(lease)
    }

    pub(crate) fn release(&self) -> Result<()> {
        let request = {
            let state = self.authority()?;
            // A confirmed closure may already have stopped the heartbeat.
            // Retrying DELETE still addresses only this original generation.
            self.transport
                .request(Method::DELETE, "/worker/lease", &state.credential.token)
                .lease(&self.lease)
                .authorize_until(state.credential.validity)
        };
        request.timeout(Duration::from_secs(5)).send(&[204])?;
        Ok(())
    }

    pub(crate) fn last_lease_expiry(&self) -> Option<String> {
        self.authority()
            .ok()?
            .lease?
            .expires_at
            .format(&Rfc3339)
            .ok()
    }

    fn renew_lease(&self, body: &Value, interruptible: bool) -> Result<Value> {
        let request = {
            let state = self.authority()?;
            let validity = if state.lease.is_some() {
                state.validity()?
            } else {
                state.credential.validity.check()?;
                state.credential.validity
            };
            self.transport
                .request(Method::PUT, "/worker/lease", &state.credential.token)
                .authorize_until(validity)
        };
        let start = monotonic_ns();
        let timeout = Duration::from_secs(8);
        let request = request.value(body)?;
        let renewed = if interruptible {
            request
                .for_worker(self.transfer.clone())
                .collection_until(Instant::now() + timeout)
                .transfer_json(&[200])
                .map_err(|error| {
                    if error.code == "collection_deadline" {
                        Error::network()
                    } else {
                        error
                    }
                })?
        } else {
            request.timeout(timeout).json(&[200])?
        };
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

    fn rotate_if_due(&self, stopped: &AtomicBool) -> Result<()> {
        if !self.authority()?.credential.validity.needs_replacement() {
            return Ok(());
        }
        let deadline = self.validity()?.earliest(Validity::budget(ROTATION_LIMIT));
        let owner = self.owner.reload(deadline, stopped)?;
        let request_limit = rotation_request_limit(deadline, stopped)?;
        owner.verify_until(request_limit)?;
        let request_limit = rotation_request_limit(deadline, stopped)?;
        let rotated = issue(&owner, &self.share, &self.worker_id, request_limit)?;
        let mut state = self.authority()?;
        rotation_request_limit(deadline, stopped)?;
        if state.credential.token == rotated.token {
            return Err(Error::local(
                "The service did not replace the expiring worker credential",
            ));
        }
        state.credential = rotated;
        Ok(())
    }

    pub fn maintain(&self) -> Maintenance {
        let lease = self.clone();
        let credential = self.clone();
        let authority = Arc::clone(&self.transfer.authority_live);
        let rotation_authority = Arc::clone(&authority);
        Maintenance::start(
            HEARTBEAT_INTERVAL,
            move |_| match lease.renew(&json!({"lease_id": lease.lease})) {
                Ok(_) => Some(HEARTBEAT_INTERVAL),
                Err(error) if error.retryable() && lease.validity().is_ok() => {
                    Some(Duration::from_secs(1))
                }
                Err(_) => {
                    authority.store(false, Ordering::Release);
                    None
                }
            },
            ROTATION_INTERVAL,
            move |stopped| {
                if !rotation_authority.load(Ordering::Acquire) {
                    return None;
                }
                // The live credential stays usable while rotation retries independently.
                let _ = credential.rotate_if_due(stopped);
                Some(ROTATION_INTERVAL)
            },
        )
    }

    pub fn inspect(&self, path: &str) -> Result<Value> {
        self.request(Method::GET, path)?
            .json_bounded(&[200], crate::data_tree::MAX_ASSIGNMENT_JSON_BYTES)
    }

    pub(crate) fn inspect_transfer(&self, path: &str) -> Result<Value> {
        self.transfer_request(Method::GET, path)?
            .json_bounded(&[200], crate::data_tree::MAX_ASSIGNMENT_JSON_BYTES)
    }
}

fn rotation_request_limit(deadline: Validity, stopped: &AtomicBool) -> Result<Validity> {
    if stopped.load(Ordering::Acquire) {
        return Err(Error::local("Worker credential rotation stopped"));
    }
    let request_limit = deadline.earliest(Validity::budget(ROTATION_REQUEST_LIMIT));
    request_limit.check()?;
    Ok(request_limit)
}

fn issue(owner: &Session, share: &str, actor: &str, deadline: Validity) -> Result<Credential> {
    let start = monotonic_ns();
    let credential = owner
        .request(Method::POST, &format!("/shares/{share}/workers"))
        .authorize_until(deadline)
        .timeout(deadline.remaining()?)
        .value(&json!({"worker_id": actor}))?
        .json(&[201])?;
    let token = required_string(&credential, "access_token")?;
    if credential["worker_id"] != actor
        || credential["share"] != share
        || !net::bearer_valid(token)
        || owner.has_bearer(token)?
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

pub struct Maintenance {
    stopped: Arc<AtomicBool>,
    heartbeat: Task,
    rotation: Task,
}

impl Maintenance {
    fn start(
        heartbeat_delay: Duration,
        heartbeat: impl FnMut(&AtomicBool) -> Option<Duration> + Send + 'static,
        rotation_delay: Duration,
        rotation: impl FnMut(&AtomicBool) -> Option<Duration> + Send + 'static,
    ) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        Self {
            heartbeat: Task::start(Arc::clone(&stopped), heartbeat_delay, heartbeat),
            rotation: Task::start(Arc::clone(&stopped), rotation_delay, rotation),
            stopped,
        }
    }

    pub fn stop(self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.heartbeat.wake.send(());
        let _ = self.rotation.wake.send(());
        let _ = self.heartbeat.thread.join();
        let _ = self.rotation.thread.join();
    }
}

struct Task {
    wake: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl Task {
    fn start(
        stopped: Arc<AtomicBool>,
        mut delay: Duration,
        mut update: impl FnMut(&AtomicBool) -> Option<Duration> + Send + 'static,
    ) -> Self {
        let (wake, wait) = mpsc::channel();
        let thread = thread::spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(delay) {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                match update(&stopped) {
                    Some(next) => delay = next,
                    None => break,
                }
            }
        });
        Self { wake, thread }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_authority_uses_the_current_lease_and_shutdown_flags() {
        let valid = Validity::budget(Duration::from_secs(30));
        let guard = TransferAuthority {
            state: Arc::new(Mutex::new(Authority {
                credential: Credential {
                    token: String::new(),
                    validity: valid,
                },
                lease: Some(Validity::budget(Duration::ZERO)),
            })),
            authority_live: Arc::new(AtomicBool::new(true)),
            interrupted: Arc::new(AtomicBool::new(false)),
        };
        let transfer = guard.clone();
        assert_eq!(transfer.check().unwrap_err().code, "stale_lease");
        guard.authority().unwrap().lease = Some(valid);
        transfer.check().unwrap();
        guard.authority_live.store(false, Ordering::Release);
        assert_eq!(transfer.check().unwrap_err().code, "stale_lease");
        guard.interrupted.store(true, Ordering::Release);
        assert_eq!(transfer.check().unwrap_err().status, 130);
    }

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

    #[test]
    fn blocked_rotation_leaves_heartbeat_running_and_can_be_stopped() {
        let (rotation, entered) = mpsc::sync_channel(0);
        let (heartbeat, renewed) = mpsc::channel();
        let rotation_active = Arc::new(AtomicBool::new(false));
        let rotation_observed = Arc::clone(&rotation_active);
        let cadence = Duration::from_millis(10);
        let bound = Duration::from_secs(2);
        let task = Maintenance::start(
            cadence,
            move |_| {
                if rotation_observed.load(Ordering::Acquire) {
                    let _ = heartbeat.send(());
                }
                Some(cadence)
            },
            Duration::ZERO,
            move |stopped| {
                rotation_active.store(true, Ordering::Release);
                let _ = rotation.send(());
                while !stopped.load(Ordering::Acquire) {
                    thread::sleep(cadence);
                }
                None
            },
        );
        entered.recv_timeout(bound).unwrap();
        // Observe independent renewals while rotation remains in progress.
        renewed.recv_timeout(bound).unwrap();
        renewed.recv_timeout(bound).unwrap();
        let (finished, complete) = mpsc::channel();
        thread::spawn(move || {
            task.stop();
            let _ = finished.send(());
        });
        complete.recv_timeout(bound).unwrap();
    }
}
