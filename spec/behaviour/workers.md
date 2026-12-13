# Worker lifecycle

`share` owns a worker on the execution host. The service never opens a connection to that host. A site may allow outbound HTTPS through a proxy under its policy. Every worker request uses the [worker API](../interfaces/api.md) with a short-lived bearer scoped to a single share and persistent worker ID. The signed-in owner obtains a replacement before the 15-minute expiry. Rotating a bearer does not change the worker, lease or assignment.

## Session protocol

1. Hold the exclusive local worker lock. Load the private binding, immutable releases, trial and per-run journals. Persist a fresh random lease UUID before acquiring an exclusive 60-second lease with `ready=false`. A second session cannot displace a live lease. Retry an ambiguous acquisition with the same UUID. An expired or explicitly released lease ID cannot be revived.
2. Use the share's [saved waiting-run limit](../interfaces/api.md#configure-the-waiting-run-limit), applying any requested change when acquiring the lease. Renew at 20-second intervals, including during transfers and trials. Use the server clock for validity. Stop new actions if the last confirmed lease might have expired, including clock uncertainty. The service fences stale sessions by checking worker, share, lease ID and expiry on every protected operation and transaction commit.
3. Reconcile **all pages** of assigned work, including terminal runs with pending deliveries. For each, compare the pinned release digest, run and assignment IDs, execution journal, last revision, log offset and result status. Reconcile any locally journaled assignment absent from the list by inspecting it directly. Resume supervision, transfer or reporting for open assignments. For a recovery-closed assignment, preserve local supervision and stop service writes. Use the [recovery evidence rules](#recover-from-a-restored-worker-journal) to establish whether a recovered assignment can make its first launch, including after a lost claim reply.
4. Once prior responsibilities have a safe disposition or explicit unknown
   state, verify the staged active release and runtime and set `ready=true`
   with the [claimable versions](../interfaces/api.md#report-claimable-versions).
   For first publication establish readiness before activation with no
   active pointer. If the active release cannot run, stay unready while
   preparing a [replacement](sharing.md#replace-an-unavailable-active-release).
   Keep a suspect worker unready if local fencing, storage or identity cannot
   be trusted. A recovering lease may finish old assignments while unready.
5. Poll for work only when there is room under the [parallel job limit](#parallel-job-limit). Claim the oldest eligible queued run by acceptance time and UUID. Persist the request key and lease ID before polling. Retry an ambiguous claim with that original pair. If the lease has been lost, reconcile the assignments under its successor before making a fresh claim with a fresh key. An empty poll returns `204`. Back off with jitter, independently from lease renewals. Follow the [claim replay contract](../interfaces/api.md#empty-claim-replies).
6. For a new assignment, persist its receipt and prepared workspace before launching. Follow the [execution contract](../interfaces/execution.md). Re-read assignment and cancellation before the launch decision. Serialize each decision under the local run lock. Report execution revisions, log offsets and final inventory independently. If the service has marked an assignment unknown, send a new revision with fresh evidence even when the worker still observes its previous local state. A recovered assignment can replay a report, never a possible launch.

Verify the exact staged digest and recorded runtime before advertising a
version for claims. Keep the active version in the set while serving it.
Withdraw a release when verification fails. Hold new claims until the
change is confirmed. Recheck unavailable published releases known to the
host on restart and in bounded background passes while serving or draining.
A verified restoration can add an older release while a newer version is
active. Use the service's reported set when resuming the claim loop.

## Parallel job limit

Use one limit for the bound share across its recipients, releases and execution modes. Under the exclusive worker lock, persist the configured count in private worker state before claiming work or starting a trial. Use `--max-parallel` when supplied, otherwise use the saved count or default to two. The limit applies independently of candidate activation.

* Reserve a free slot before sending a claim. Keep the reservation until the response or reconciliation establishes the result. A successful claim converts the reservation into the assignment's slot. A confirmed no-work response or other definitive absence of an assignment releases it.
* Each assignment occupies one slot from claim until the service confirms a terminal execution report. Count input staging, local execution, scheduler queue time, pending cancellation and unknown execution state. For a recovery-closed or expired assignment, release an occupied slot only with definitive evidence that execution ended or never started. Output and log delivery can continue after the slot is released.
* A prepared [smoke trial](sharing.md#trial) gets the next free slot before another claim. Reserve it before preparing to launch the trial and hold it until definitive evidence establishes that the trial execution has ended or never started. A timeout alone supplies no such evidence.

On restart, reconcile every page of assignments and the trial journals before making a new claim or starting a trial. Count all nonterminal assignments and trials whose execution may still be live. If the owner lowers the limit below the occupied count, continue supervising the existing work and wait for the count to fall below the limit before using another slot.

A full worker continues to renew its lease, supervise its jobs and deliver logs and results. Apply the normal [admission rules](runs.md#admission) independently of available slots. Unassigned accepted runs wait in the service queue and use slots only after claim.

## Recover from a restored worker journal

Use the [operator procedure](recovery.md#operator-reconciliation) before
starting a worker on restored state. A readable snapshot can establish the
recorded identity and the events it contains. Before using a missing
intent to authorize a first launch, establish that trusted launch history
covers the original claim through the fencing of any earlier launch
authority. Treat any in-flight launch from that interval as possible until
it is resolved. For a known restore or any unverified interval, establish
coverage using evidence independent of the copy.

* If a surviving supervisor or author-controlled execution record identifies
  the original execution, resume supervision or replay its terminal
  evidence. Match it to the service, worker, run, assignment and pinned
  release before acting.
* If reliable evidence establishes that the program never started and a
  previous worker can no longer start it, continue the original first launch
  only under its normal lease and cancellation checks. A complete independent
  launch record covering the relevant interval can supply that proof. Use
  the existing finalization rule for a definitive launch failure.
* If the evidence is inconclusive, report `unknown` for unfinished work.
  Preserve the assignment, release pin, pending cancellation and occupied
  job slot. Tell the owner which run needs evidence. Use the confirmed
  service outcome for terminal work and reconcile its pending delivery.

## Draining on shutdown

The first Ctrl+C with `--drain-on-stop` while serving an active version asks
the service to set `draining: true` on the current lease. Pause new claim
requests until the transition is confirmed and resolve any in-flight claim.
Keep supervising, reporting and renewing. Pause pending trials and activation
requests at the first interrupt. Retry an ambiguous drain request on the same
lease while authority is valid. Announce that the share is closed to submissions
only after confirmation.

* After confirmation, continue normal claims up to the [parallel job limit](#parallel-job-limit)
  for eligible accepted runs across pinned versions. A queued run with an
  unavailable release stays pending during its recovery window. When only
  those runs remain, report the wait and keep renewing and polling for
  restoration or closure. Continue reconciling any trial that may have
  launched until definitive evidence resolves its execution.
* Establish an empty queue with a fresh `204` from claim under the confirmed
  draining lease, after resolving earlier claim requests. Stop claiming at that
  point. Finish outstanding assignments and confirm an empty fresh assignment
  snapshot. The snapshot includes every assignment with nonterminal execution,
  open logs or a pending result. A finalized incomplete result counts as delivered. Continue renewing
  and report the pending phase while waiting for evidence or delivery.
* If automatic recovery closure leaves a run's required delivery unsettled, report the failed drain, detach safely and exit 1.
* Once the queue and assignments are settled and any launched trial is reconciled,
  release the lease. A confirmed release completes the drain. If authority is lost
  before these checks are complete or release cannot be confirmed after retry,
  detach and report the failure. Preserve evidence and follow the expiry rules below.

A second Ctrl+C at any stage follows the immediate detach path. A later
invocation recovers the remaining work under a new generation and resumes
admission once ready. The drain belongs to the lease that entered it.

## Losing the session

On immediate detach, stop claiming and launching, close admission by releasing the lease, flush journals and detach without signalling the program. Supervised local children must survive foreground process termination and preserve terminal evidence in the host journal. A scheduler job remains the wrapper's responsibility. When release cannot reach the service, server admission ends at lease expiry. Inform the owner of the last confirmed expiry.

On lost authority stop new launches and remote writes. Preserve local observation and logs. A replacement session may recover the same worker's assigned runs after fencing the prior lease. Lease expiry alone neither cancels work nor proves failure. Guard against the old process continuing locally using a host lock and one durable per-run launch decision. A copied state directory is never a second valid authority.

When the service [closes recovery](retention.md#automatic-recovery-closure),
stop service writes for the run and preserve the original host evidence.
Use the [restoration evidence rules](#recover-from-a-restored-worker-journal) when the host launch history is incomplete. Quarantine contradictions, retaining the unknown observation and the original execution identity.
