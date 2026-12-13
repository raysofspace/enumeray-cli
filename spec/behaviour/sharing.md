# Sharing and versioning

## Binding and staging

On first share, create a private project binding under a lock, with a cryptographically random 128-bit reference and worker UUID. Reserve it for the authenticated owner. An exact owner retry recovers the reservation. A collision with someone else's reference is a conflict. An account change never takes over a binding. On subsequent starts check the recorded service, owner, worker and active version before resuming.

Validate [publication.json](../interfaces/publication.md) before activation. Copy declared files and fixtures into a new private staging directory, verify the bytes and runtime, derive the [version digest](../interfaces/publication.md#version-identity) and atomically install the immutable release. Recheck a pre-existing release before reuse. Detect substitution during traversal. A changed, unreadable or unsafe tree fails staging.

Send the digest, smoke requirement and public description to the service. It validates the public contract independently, rejects a differing projection for an existing digest, and reserves a version and, if required, a trial UUID. Keep the exact candidate with its [saved activation expectations](#activation-and-availability). The owner authenticates the worker for [reconciliation](workers.md).

## Publish an update

Edit the project, stop the foreground `share` process and run `share` again
from the same project with its binding and private worker state. Wait for the
first process to exit before restarting. The restarted worker uses the same
share reference. Each activated version has its own immutable staged release
under the [private worker state](../interfaces/workspace.md#author-project).
Editing source in the project leaves those installed bytes intact.

* Admission closes when the previous process releases its lease or its lease
  expires, or earlier if the author requested a [drain](workers.md#draining-on-shutdown).
  The next process acquires a new lease with `ready=false` and reconciles prior
  assignments before reading the edited manifest. It can recover execution,
  cancellation, logs and results for assigned work during this interval.
* Verify the digest of the active staged release and its [recorded runtime](../interfaces/execution.md#invocation).
  Once the [readiness checks](workers.md#session-protocol) pass, restore
  admission to the active version. Then stage and test the edited project as
  a candidate while the active release continues serving. A broken edit or
  failed trial leaves that release available as long as it remains usable.
* If the active staged release or runtime is unavailable, leave admission
  closed and identify the affected version and dependency. Continue safe
  reconciliation and reporting. Either restore that exact release and runtime
  or [publish a verified replacement](#replace-an-unavailable-active-release)
  under the same share.

Activation selects the version for new submissions. Previously accepted runs,
including queued runs, keep their original pin and use the matching release. See
[activation and availability](#activation-and-availability).

### Replace an unavailable active release

After reconciling prior assignments on the bound host, keep its lease
unready while staging and verifying the replacement. If the candidate
declares a trial, run it under the usual job slot limit. Keep the saved
activation expectations and trial evidence. Request
[`open_admission: true`](../interfaces/api.md#candidate-activation)
when activating a different verified version. The service publishes the
candidate and makes it claimable in the same commit that makes the lease
ready. A failed trial or rejected activation leaves admission closed.

When B replaces unavailable A, new runs pin to B. The worker claims the
oldest eligible run among the versions it has verified. An unclaimed A run
keeps its [recovery deadline](retention.md#unclaimed-runs-during-worker-outages)
and waiting place. To resume that work, restore the exact staged release and
recorded runtime, then [advertise A for claims](../interfaces/api.md#report-claimable-versions)
before its deadline. This leaves B selected for fresh submissions.
Existing assignments remain bound to the original execution evidence and
release.

## Trial

| Situation | Required action |
| --- | --- |
| No `smoke_test` | Skip execution. Send a null trial at activation. |
| Declared fixture | Create a private trial under its assigned UUID with the same staged release, runtime, default expansion, entrypoint, hooks and verification as a normal run. Use the trial UUID for `TOOL_RUN_ID`. Never admit recipients to a trial. |
| Process started or scheduler receipt uncertain | Recover the persisted trial identity, launch intent, original deadline and workspace. Reconcile before any decision. A restart cannot restart the clock or repeat a possible launch. |
| Successful trial | Compare the finalized output tree against the declared expected fixture byte for byte. Persist the passing identity and digest before sending the owner's attestation. |
| Mismatch, timeout, failure or unknown | Keep the prior activation. Record the evidence and report the failing path or phase. Cancel where supported, retaining uncertain external work for reconciliation. Never publish a timed-out trial on late success. |

The trial waits for a slot under the [parallel job limit](workers.md#parallel-job-limit).
Once it has a slot, read `smoke_test_timeout_seconds` from the staged
manifest or use 120 seconds. Set the deadline from the initial trial
start before launch. The budget covers launch, execution, hooks, any
waiting after launch, fetch and comparison. Persist the absolute UTC
deadline with the trial identity before launch. Enforce elapsed time
while running and use the recorded deadline on restart. An interrupted
or uncertain trial keeps its original ID and deadline. After confirmed failure, a deliberate new registration with a fresh key gets a new trial UUID, including when a site dependency was repaired and the digest is unchanged. The version ID is stable. A recorded pass is reusable only for the current trial, digest and bound worker. This is a trusted owner's assertion about that host. The service validates the matching trial identity and digest.

## Activation and availability

Before staging the candidate, read the current active version and
`activation_seq` together from the [owner's reservation response](../interfaces/api.md#candidate-activation).
Persist that pair in the candidate's activation journal before staging or
testing it, and reuse the pair on recovery. Read the active display name
after capturing the pair if it is needed for the candidate. Persist the
exact activation request and key before sending.

[Activation](../interfaces/api.md#candidate-activation) commits the active
version, display name, incremented sequence and claim eligibility atomically.
Replacement from an unready lease also makes that lease ready in the same
commit. Reactivating the same version also increments the sequence. If an update prepared at A's
first activation arrives after A was replaced and then restored, the later
sequence rejects it. A losing writer reports the conflict and reads the current
publication. A fresh activation requires the author's decision and a new key
with newly observed expectations.

Reconcile a lost reply using the exact saved request and key, then read the
current publication. The stored response confirms the original operation's
outcome. If the original lease is fenced, inspect the current publication
and reconcile under the successor lease. Use the current publication and
lease response to decide what to serve.

The display override never changes the reference or creates a new digest. Each fresh acceptance checks the active pointer again. An accepted run keeps its version and worker, including across restart. Its staged release remains protected by the [reclamation rules](#reclaim-staged-releases).

First activation failure leaves an inaccessible reservation. On update failure, keep serving the prior verified version when the worker is healthy, emit a candidate failure diagnostic and leave the display name intact. A worker unable to serve safely must close admission. A new process with a failed candidate can recover the previous active release from the binding. Exit with an error if no usable version exists.

`share --with` issues an invitation only after the requested activation succeeds. Ctrl+C closes admission through [drain or lease release](workers.md#draining-on-shutdown). Lease expiry closes admission if the worker loses contact. The stable share continues to support authorized inspection and access management while offline. Stopping admission is the baseline way to withdraw service. Permanent share deletion is outside this version.

## Reclaim staged releases

The worker reclaims eligible superseded staged copies in bounded background
passes after startup reconciliation and while it serves the share. Keep
the activation records and the immutable published version identity.

1. Under the exclusive local worker lock, serialize the reclamation decision
   for this digest against staging, activation and new local uses of the
   release. Keep it while a run, trial, hook or pending activation may
   still use it. Treat unconfirmed execution, incomplete journal evidence
   and an activation that may still commit as reasons to keep the copy.
2. While holding that local exclusion, obtain a fresh [service decision](../interfaces/api.md#inspect-staged-release-reclamation).
   Require a true decision for the same version, digest and still-current
   lease. If the check fails or the worker loses its lease before detachment,
   keep the release and check again after reconciliation. Apply the decision
   within this attempt.
3. Withdraw any claim eligibility for that version under the same local
   exclusion. Durably detach the exact `releases/<digest>/` directory by
   renaming it to a private cleanup path before releasing local exclusion. Delete the
   detached tree without following links. Retry interrupted deletion
   against that detached path. The author's project and per-run state are
   outside the reclamation target.

To reactivate a reclaimed version, stage and verify the exact recorded digest
and runtime under the same local exclusion before sending activation. Apply
the usual trial and conditional activation rules. If the release cannot be
restaged, report the version and preserve the current publication.
