use super::{execution_terminal, local_lock_identity, protected_lock_is_held, recovery_closed};
use crate::local::{self, Dir, required_id, required_number, required_string};
use crate::worker_session::Validity;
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

pub(super) struct Publisher {
    _lock: File,
    identity: Value,
    lease: String,
}

impl Publisher {
    pub(super) fn open(job: &Dir, lease: &str) -> Result<Self> {
        if !private_directory(job) {
            return Err(Error::local(
                "Supervisor control requires an owner-only run directory",
            ));
        }
        let staging = format!(".cancel-authority-{}", local::unique());
        let file = job.create_file(&staging, Mode::RUSR | Mode::WUSR)?;
        let result = (|| {
            flock(&file, FlockOperation::NonBlockingLockExclusive).map_err(io::Error::from)?;
            job.rename(&staging, job, AUTHORITY_LOCK)?;
            let identity = local_lock_identity(&fstat(&file).map_err(io::Error::from)?);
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

    pub(super) fn request(
        &self,
        job: &Dir,
        binding: Value,
        assignment: &Value,
        authority: Validity,
    ) -> Result<()> {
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
        deadline.check()?;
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
        job.write_json(REQUEST, &body)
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

    #[test]
    fn cancellation_mailbox_requires_the_confirmed_assignment_and_current_writer() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let job = Dir::open(&temp, false)
            .unwrap()
            .mkdir(&local::unique())
            .unwrap();
        let mut assignment = json!({
            "assignment_id": local::unique(),
            "digest": "a".repeat(64),
            "revision": 7,
            "run": {
                "run_id": local::unique(),
                "version_id": local::unique(),
                "share": "sh_0123456789abcdef0123456789abcdef",
                "state": "running",
                "cancellation": "none",
            },
        });
        let mut launch = json!({"supervisor_lock": {"device": 1, "inode": 2}});
        assert!(binding(&launch, &assignment).unwrap().is_none());
        launch["cancellation_control"] = json!(local::unique());
        let target = binding(&launch, &assignment).unwrap().unwrap();
        let first = Publisher::open(&job, &local::unique()).unwrap();
        let authority = Validity::budget(Duration::from_secs(30));
        assert!(
            first
                .request(&job, target.clone(), &assignment, authority)
                .is_err()
        );
        assert!(pending(&job, &target).is_none());

        assignment["run"]["cancellation"] = json!("requested");
        first
            .request(&job, target.clone(), &assignment, authority)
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
            .request(&job, target.clone(), &assignment, authority)
            .unwrap();
        let successor = Publisher::open(&job, &local::unique()).unwrap();
        assert!(pending(&job, &target).is_none());
        drop(first);
        successor
            .request(&job, target.clone(), &assignment, authority)
            .unwrap();
        assert!(pending(&job, &target).is_some());
        drop(successor);
        assert!(pending(&job, &target).is_none());

        std::fs::remove_dir_all(&job.path).unwrap();
    }
}
