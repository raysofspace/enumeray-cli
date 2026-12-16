use super::{
    check_launch_identity, execution_terminal, local_lock_identity, matched_live_supervisor,
    protected_lock_is_held, recovery_closed,
};
use crate::local::{self, Dir, required_id, required_number, required_string};
use crate::worker_session::{TransferAuthority, Validity};
use crate::{Error, Result};
use rustix::fs::{FlockOperation, Mode, flock, fstat};
use serde_json::{Value, json};
use std::fs::File;
use std::io;
use std::time::Duration;

const REQUEST: &str = "cancellation-request.json";
const AUTHORITY_LOCK: &str = "cancellation-authority.lock";
const MAX_REQUEST: usize = 2048;
const WINDOW: Duration = Duration::from_secs(2);
const UNAVAILABLE: &str = "cancellation_control_unavailable";

fn private_directory(job: &Dir) -> bool {
    job.identity().is_ok_and(|stat| {
        stat.st_uid == rustix::process::geteuid().as_raw() && stat.st_mode & 0o7777 == 0o700
    })
}

pub(super) fn validity(lease: Validity) -> Validity {
    lease.earliest(Validity::budget(WINDOW))
}

pub(super) fn binding(launch: &Value, assignment: &Value) -> Result<Option<Value>> {
    if launch.get("cancellation_control").is_none() {
        return Ok(None);
    }
    Ok(Some(json!({
        "incarnation": required_id(launch, "cancellation_control")?,
        "run_id": required_id(&assignment["run"], "run_id")?,
        "assignment_id": required_id(assignment, "assignment_id")?,
        "version_id": required_id(&assignment["run"], "version_id")?,
        "share": required_string(&assignment["run"], "share")?,
        "digest": required_string(assignment, "digest")?,
        "supervisor_lock": launch["supervisor_lock"],
    })))
}

fn unavailable(error: Error) -> Error {
    Error::new(1, UNAVAILABLE, error.message)
}

fn live_binding(job: &Dir, assignment: &Value) -> Result<Option<Value>> {
    let launch = job.live_json("launch.json")?;
    check_launch_identity(&launch, assignment)?;
    if launch["state"] != "running" || !matched_live_supervisor(job, &launch)? {
        return Ok(None);
    }
    binding(&launch, assignment)
}

#[derive(Default)]
pub(super) struct RecoveredControl {
    writer: Option<Publisher>,
    unavailable_reported: bool,
}

impl RecoveredControl {
    pub(super) fn deliver(
        &mut self,
        job: &Dir,
        assignment: &Value,
        lease: &str,
        validity: Validity,
        authority: &TransferAuthority,
    ) -> Result<()> {
        authority.check()?;
        let Some(expected) = live_binding(job, assignment)? else {
            self.writer = None;
            return Ok(());
        };
        let outcome = (|| {
            let writer = match self.writer.as_ref() {
                Some(writer) => writer,
                None => self
                    .writer
                    .insert(Publisher::open(job, lease, || authority.check())?),
            };
            writer.request(job, &expected, assignment, validity, || {
                let Some(current) = live_binding(job, assignment)? else {
                    return Ok(false);
                };
                if current != expected {
                    return Err(Error::local(
                        "The original supervisor's control binding changed",
                    ));
                }
                authority.check()?;
                Ok(true)
            })
        })();
        match outcome {
            Ok(true) => self.unavailable_reported = false,
            Ok(false) => self.writer = None,
            Err(error) if error.code == UNAVAILABLE => {
                self.writer = None;
                if !self.unavailable_reported {
                    let run = required_id(&assignment["run"], "run_id")?;
                    eprintln!(
                        "Run {run} cancellation is pending. Local supervisor control is unavailable. {error}"
                    );
                    self.unavailable_reported = true;
                }
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

struct Publisher {
    _lock: File,
    identity: Value,
    lease: String,
}

impl Publisher {
    fn open(job: &Dir, lease: &str, authorize: impl FnOnce() -> Result<()>) -> Result<Self> {
        if !private_directory(job) {
            return Err(unavailable(Error::local(
                "Supervisor control requires an owner-only run directory",
            )));
        }
        let staging = format!(".cancel-authority-{}", local::unique());
        let file = job
            .create_file(&staging, Mode::RUSR | Mode::WUSR)
            .map_err(unavailable)?;
        let result = (|| {
            flock(&file, FlockOperation::NonBlockingLockExclusive)
                .map_err(|error| unavailable(io::Error::from(error).into()))?;
            authorize()?;
            job.rename(&staging, job, AUTHORITY_LOCK)
                .map_err(unavailable)?;
            let identity = local_lock_identity(
                &fstat(&file).map_err(|error| unavailable(io::Error::from(error).into()))?,
            );
            Ok(Self {
                _lock: file,
                identity,
                lease: lease.to_owned(),
            })
        })();
        if result.is_err() {
            let _ = job.remove_file(&staging);
        }
        result
    }

    fn request(
        &self,
        job: &Dir,
        binding: &Value,
        assignment: &Value,
        authority: Validity,
        authorize: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        let run = &assignment["run"];
        if run["cancellation"] != "requested"
            || execution_terminal(&run["state"])
            || recovery_closed(assignment)
        {
            return Err(Error::local(
                "The original assignment has no live cancellation request",
            ));
        }
        let deadline = validity(authority);
        if deadline.check().is_err() {
            return Ok(false);
        }
        let [monotonic, wall] = deadline.local_arguments();
        let body = json!({
            "schema_version": 1,
            "binding": binding,
            "lease_id": self.lease,
            "revision": required_number(assignment, "revision")?,
            "writer_lock": self.identity,
            "monotonic": monotonic,
            "wall": wall,
        });
        if job
            .stat(REQUEST)
            .map_err(unavailable)?
            .is_some_and(|stat| !local::regular(&stat))
        {
            return Err(unavailable(Error::local(
                "Unsafe supervisor control destination",
            )));
        }
        let staging = format!(".cancel-request-{}", local::unique());
        let result = (|| {
            job.write_new(&staging, &local::canonical(&body)?, Mode::RUSR | Mode::WUSR)
                .map_err(unavailable)?;
            // A stop observed while storage is staging prevents publication.
            // A request already authorized here can finish in flight.
            if !authorize()? || deadline.check().is_err() {
                return Ok(false);
            }
            job.rename(&staging, job, REQUEST).map_err(unavailable)?;
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            let _ = job.remove_file(&staging);
        }
        result
    }
}

pub(super) fn pending(job: &Dir, binding: &Value) -> Option<Validity> {
    if !private_directory(job) {
        return None;
    }
    let before = job.stat(REQUEST).ok()??;
    if !local::regular(&before)
        || before.st_uid != rustix::process::geteuid().as_raw()
        || before.st_mode & 0o7777 != 0o600
    {
        return None;
    }
    let request = job.live_json_bounded(REQUEST, MAX_REQUEST).ok()?;
    let after = job.stat(REQUEST).ok()??;
    if local_lock_identity(&before) != local_lock_identity(&after)
        || request["schema_version"] != 1
        || request["binding"] != *binding
    {
        return None;
    }
    required_id(&request, "lease_id").ok()?;
    required_number(&request, "revision").ok()?;
    let deadline =
        Validity::from_local_arguments(request["monotonic"].as_str()?, request["wall"].as_str()?)?;
    // The writer holds this specific generation's lock only while its
    // assignment task can act. A successor replaces the inode, not the guard.
    if !deadline.is_live_within(WINDOW)
        || !protected_lock_is_held(job, AUTHORITY_LOCK, &request["writer_lock"]).ok()?
    {
        return None;
    }
    Some(deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn assigned_run() -> Value {
        json!({
            "assignment_id": local::unique(),
            "digest": "a".repeat(64),
            "revision": 7,
            "run": {
                "run_id": local::unique(),
                "version_id": local::unique(),
                "share": "sh_0123456789abcdef0123456789abcdef",
                "state": "running",
                "cancellation": "requested",
            },
        })
    }

    #[test]
    fn cancellation_mailbox_requires_the_confirmed_assignment_and_current_writer() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let mut assignment = assigned_run();
        assignment["run"]["cancellation"] = json!("none");
        let mut launch = json!({"supervisor_lock": {"device": 1, "inode": 2}});
        assert!(binding(&launch, &assignment).unwrap().is_none());
        launch["cancellation_control"] = json!(local::unique());
        let target = binding(&launch, &assignment).unwrap().unwrap();
        let first = Publisher::open(&job, &local::unique(), || Ok(())).unwrap();
        let authority = Validity::budget(Duration::from_secs(30));
        assert!(
            first
                .request(&job, &target, &assignment, authority, || Ok(true))
                .is_err()
        );
        assert!(pending(&job, &target).is_none());

        assignment["run"]["cancellation"] = json!("requested");
        first
            .request(&job, &target, &assignment, authority, || Ok(true))
            .unwrap();
        assert!(pending(&job, &target).is_some());
        let mut other_launch = target.clone();
        other_launch["incarnation"] = json!(local::unique());
        assert!(pending(&job, &other_launch).is_none());
        let mut other_assignment = target.clone();
        other_assignment["assignment_id"] = json!(local::unique());
        assert!(pending(&job, &other_assignment).is_none());

        let mut invalid = job.live_json(REQUEST).unwrap();
        let [monotonic, wall] = authority.local_arguments();
        invalid["monotonic"] = json!(monotonic);
        invalid["wall"] = json!(wall);
        job.write_json(REQUEST, &invalid).unwrap();
        assert!(pending(&job, &target).is_none());
        invalid["monotonic"] = json!("0");
        invalid["wall"] = json!("0");
        job.write_json(REQUEST, &invalid).unwrap();
        assert!(pending(&job, &target).is_none());

        first
            .request(&job, &target, &assignment, authority, || Ok(true))
            .unwrap();
        let successor = Publisher::open(&job, &local::unique(), || Ok(())).unwrap();
        assert!(pending(&job, &target).is_none());
        drop(first);
        successor
            .request(&job, &target, &assignment, authority, || Ok(true))
            .unwrap();
        assert!(pending(&job, &target).is_some());
        drop(successor);
        assert!(pending(&job, &target).is_none());

        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn recovered_cancellation_ignores_a_reused_numeric_pid() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let fixture = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let original = fixture.mkdir("original").unwrap();
        let substitute = fixture.mkdir("substitute").unwrap();
        let assignment = assigned_run();
        let supervisor_name = super::super::SUPERVISOR_LOCK;
        let original_lock = original.lock(supervisor_name).unwrap();
        let substitute_lock = substitute.lock(supervisor_name).unwrap();

        // Both views have the same simulated PID. Observe cancellation through
        // the recovered supervisor mailbox, before it could reach a process.
        let simulated_pid = 1_u32 << 30;
        let launch = json!({
            "schema_version": 1,
            "run_id": assignment["run"]["run_id"],
            "assignment_id": assignment["assignment_id"],
            "digest": assignment["digest"],
            "state": "running",
            "supervisor_pid": simulated_pid,
            "supervisor_lock": local_lock_identity(&fstat(&original_lock).unwrap()),
            "cancellation_control": local::unique(),
        });
        let substitute_launch = json!({
            "state": "running",
            "supervisor_pid": simulated_pid,
            "supervisor_lock": local_lock_identity(&fstat(&substitute_lock).unwrap()),
            "cancellation_control": local::unique(),
        });
        assert_eq!(
            substitute_launch["supervisor_pid"],
            launch["supervisor_pid"]
        );
        assert!(matched_live_supervisor(&substitute, &substitute_launch).unwrap());
        assert!(!matched_live_supervisor(&substitute, &launch).unwrap());
        let target = binding(&launch, &assignment).unwrap().unwrap();
        let substitute_target = binding(&substitute_launch, &assignment).unwrap().unwrap();

        // Recovery reads the same saved launch in both cases.
        original.write_json("launch.json", &launch).unwrap();
        substitute.write_json("launch.json", &launch).unwrap();
        let authority = TransferAuthority::fixture(
            "worker",
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
        );
        let lease = local::unique();
        let validity = Validity::budget(Duration::from_secs(30));
        let mut control = RecoveredControl::default();

        assert_eq!(assignment["run"]["cancellation"], "requested");
        control
            .deliver(&substitute, &assignment, &lease, validity, &authority)
            .unwrap();
        assert!(substitute.stat(REQUEST).unwrap().is_none());
        assert!(pending(&substitute, &substitute_target).is_none());

        control
            .deliver(&original, &assignment, &lease, validity, &authority)
            .unwrap();
        assert!(pending(&original, &target).is_some());
        assert!(pending(&original, &substitute_target).is_none());

        std::fs::remove_dir_all(&fixture.path).unwrap();
    }

    #[test]
    fn unavailable_local_control_keeps_cancellation_pending_and_retries() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let assignment = assigned_run();
        let supervisor_name = super::super::SUPERVISOR_LOCK;
        let supervisor = job.lock(supervisor_name).unwrap();
        let launch = json!({
            "schema_version": 1,
            "run_id": assignment["run"]["run_id"],
            "assignment_id": assignment["assignment_id"],
            "digest": assignment["digest"],
            "state": "running",
            "supervisor_lock": local_lock_identity(&fstat(&supervisor).unwrap()),
            "cancellation_control": local::unique(),
        });
        job.write_json("launch.json", &launch).unwrap();
        let target = binding(&launch, &assignment).unwrap().unwrap();
        let live = Arc::new(AtomicBool::new(true));
        let interrupted = Arc::new(AtomicBool::new(false));
        let authority = TransferAuthority::fixture("worker", live, interrupted);
        let lease = local::unique();
        let validity = Validity::budget(Duration::from_secs(30));
        let mut control = RecoveredControl::default();

        for blocked_path in [AUTHORITY_LOCK, REQUEST] {
            job.mkdir(blocked_path).unwrap();
            control
                .deliver(&job, &assignment, &lease, validity, &authority)
                .unwrap();
            assert!(control.unavailable_reported);
            assert!(control.writer.is_none());
            assert!(authority.check().is_ok());
            assert_eq!(assignment["run"]["cancellation"], "requested");
            assert!(pending(&job, &target).is_none());
            std::fs::remove_dir(job.path.join(blocked_path)).unwrap();
        }

        control
            .deliver(&job, &assignment, &lease, validity, &authority)
            .unwrap();
        assert!(!control.unavailable_reported);
        assert!(pending(&job, &target).is_some());
        drop(control);
        assert!(pending(&job, &target).is_none());
        std::fs::remove_dir_all(&job.path).unwrap();
    }

    #[test]
    fn an_authority_loss_after_staging_prevents_request_publication() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let assignment = assigned_run();
        let launch = json!({"supervisor_lock": {"device": 1, "inode": 2},
            "cancellation_control": local::unique()});
        let target = binding(&launch, &assignment).unwrap().unwrap();
        let writer = Publisher::open(&job, &local::unique(), || Ok(())).unwrap();
        let validity = Validity::budget(Duration::from_secs(30));

        for (renewed, stopped, code) in [(true, true, "interrupted"), (false, false, "stale_lease")]
        {
            let live = Arc::new(AtomicBool::new(true));
            let interrupted = Arc::new(AtomicBool::new(false));
            let authority =
                TransferAuthority::fixture("worker", Arc::clone(&live), Arc::clone(&interrupted));
            let error = writer
                .request(&job, &target, &assignment, validity, || {
                    assert!(
                        job.names()?
                            .iter()
                            .any(|name| name.starts_with(".cancel-request-"))
                    );
                    assert!(job.stat(REQUEST)?.is_none());
                    live.store(renewed, Ordering::Release);
                    interrupted.store(stopped, Ordering::Release);
                    authority.check().map(|()| true)
                })
                .unwrap_err();
            assert_eq!(error.code, code);
            assert_eq!(job.names().unwrap(), [AUTHORITY_LOCK]);
            assert!(pending(&job, &target).is_none());
        }
        std::fs::remove_dir_all(&job.path).unwrap();
    }
}
