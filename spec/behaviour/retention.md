# Retention and deletion

Retention is measured by server UTC time. User-visible expiry ends access atomically. Physical cleanup runs asynchronously, can be retried safely and must recheck references under lock before deleting bytes. A failed cleanup stays queued. An inaccessible storage backend is never evidence that a referenced file has been deleted.

| Data | Eligibility for removal |
| --- | --- |
| Open upload | After 24 hours without a new committed part. Abort multipart storage and remove temporary parts. An actively verifying sealed set remains protected until verified or definitively failed. |
| Verified unattached file | Seven days after verification. Retain the immutable reservation metadata needed to restore an expired blob under its original authorization. |
| Attached inputs, logs, output bytes and run detail | Keep through the [recorded run retention deadline](#run-retention). |
| Access and replay | Invitation, consumed verifier and sensitive replay lifetimes follow [access](access.md) and [API replay](../interfaces/api.md#replay-and-concurrent-mutations). Destroy invalidated secret envelopes immediately. Retain the audit identity of a revocation. |
| Empty claim reply | Reclaim the replay record after the original lease is permanently closed. Preserve the lease fence. See [empty claim replies](../interfaces/api.md#empty-claim-replies). |
| Run key | Preserve an irreversible keyed request fingerprint, principal, operation, key and expired run ID as a permanent tombstone. No file names, parameters, logs, tokens or bytes in this record. An expired replay cannot create work. |
| Host state | Retain unresolved trials, intents, workspaces and unsent reports. Reclaim a finished run's working files only after terminal, output and log acknowledgements are durable. Keep activation records. The worker reclaims inactive staged copies under the [release reclamation rules](sharing.md#reclaim-staged-releases). |
| Recipient copies | Remain under the recipient's control. Completed transfer scratch is removable after verification. No service action remotely deletes a local bundle or export. |

## Run retention

A deployment sets the recovery and run retention durations independently.
Each defaults to 30 days of 86,400 seconds. A new recovery window uses
the configured recovery duration for its initial deadline and any
extensions. A new expiry uses the retention duration in effect when
the expiry is recorded. Configuration changes preserve existing
recovery deadlines, their extension durations and recorded expiries.

Set `Run.expires_at` on normal completion, measured from the last service
commit among terminal confirmation, result finalization and log closure.
For work whose recovery is closed automatically, measure the retention
duration from the closure commit. Before either condition, `expires_at`
is null. The service records the exact UTC expiry once. `GET /runs` lists
retained runs and omits expired runs on every page.

## Automatic recovery closure

Expose a window in `Run.recovery` and `RunSummary.recovery` with its reason,
UTC deadline and nullable closure time. A normally cleared window returns
to null. Use the same configured duration for both cases below.

### Unclaimed runs during worker outages

Open a window with `reason: "worker_unavailable"` for each unassigned queued
run when its pinned version loses [claim eligibility](../interfaces/api.md#report-claimable-versions).
A live ready lease can still claim eligible versions during a drain or
when a job slot becomes free. Base the deadline on the recorded lease expiry
or the commit time when the lease or version lost claim eligibility.
Use the configured recovery duration when recording that loss. Persist
the deadline across restart or delayed maintenance. Renewals and activation
of a different version preserve the window while the pin is unavailable.

If the pinned version becomes claimable before the deadline, clear the
window and keep the original acceptance order. A later loss of eligibility
opens a new window. An explicit pre-assignment cancellation before the
deadline clears the open window and finalizes normally.

At or after the deadline, apply closure if the run is still queued and
unassigned and the pinned version did not become claimable before the
deadline. Serialize the decision with version eligibility, claim and
cancellation. Apply any due closure before allowing a claim or counting
waiting runs for fresh admission, even when the version returns after the
deadline or maintenance has not yet run. Apply the same decision on a fresh authorized run read or
listing snapshot. During an open window the run stays queued and keeps its
version pin.

For a due unclaimed run, use pre-assignment cancellation. In one commit,
record `state: "cancelled"`, `cancellation: "confirmed"`, null `started_at`,
the service finish time, closed empty logs and the finalized empty
incomplete result. Stamp `recovery.closed_at` and record expiry and the
audit event in that commit. Free the waiting place. A later worker cannot
claim it. Keep the closure reason with the run through retention. Exact
submission replays still return the original acceptance receipt.

### Execution or delivery recovery

Open a window with `reason: "execution_or_delivery"` when an assigned run
becomes `unknown` or execution becomes terminal while its result or log
closure is pending. Record `Run.recovery.deadline` from that commit time.
A confirmed running or queued assignment has no open recovery window.
When evidence resolves the run to running or queued, or normal delivery
completes, clear the open window.

While the window is open, extend the deadline from the service commit
time of qualifying progress. This includes new authoritative evidence of
execution state or timing, a newly committed log suffix or output part,
first successful verification of an output, result finalization or log
closure. Replays, status reads, lease renewals and reports that add no
execution evidence preserve the deadline. The [observation revision](runs.md#observation-order)
orders changes to the recovery window.

At or after the recovery deadline, close recovery when it is still open.
Evaluate progress and closure under the same run lock using the database
time of the transition. A committed progress transition extends the
window only if its transition time precedes the deadline. Apply a due
closure before returning a fresh run observation or allowing a run
mutation, even when background maintenance is delayed.

Commit `Run.recovery.closed_at`, the expiry and the audit record together.
Use the actual closure commit time, so retained data gets the full
configured retrieval window. Preserve the last evidenced execution and
cancellation states, the finalized result if present, and the committed
log prefix. The service fences further run writes and permits authorized
reads of retained data until expiry. Unattached uploads and files
on the execution host follow their usual rules. A closed recovery is final.

## Expiry

On authorized retrieval at or after expiry, return `410 run_expired`.
Preserve already verified local bytes and the last trustworthy receipt.
Operators must distinguish active storage from encrypted backups. Restoring
a backup must reapply recovery closure, expiry, revocation and tombstones
before allowing access or admission.
