# Failure and recovery

Separate a failed transport attempt from the logical action. Before each side effect retain enough identity to discover its outcome. An operation that might have committed must first be observed or replayed with its original identity. Safety takes priority over automatically completing an uncertain launch.

## Retry policy

Apply [HTTP replay rules](../interfaces/api.md#replay-and-concurrent-mutations). Retry transport interruption, retryable 5xx and rate limits with exponential delays starting at 250 ms, doubling to a 10-second ceiling with full jitter. Respect a longer `Retry-After`. Refresh expired authorization once. Never downgrade TLS, follow a credentialed cross-origin redirect, retry validation or permission failures blindly, or substitute a fresh mutation key.

Bound each ordinary connection attempt to ten seconds and each stalled
response to 60 seconds without progress. A finite operation returns exit 1
after five consecutive failed attempts. Report the recovery action and
include the run reference and last trustworthy observation when available.
Use the service UUID as the run reference for a command using `--run-id`.
[Retained log output](../interfaces/cli.md#logs) describes when raw redirected
streams carry only log bytes and JSON is needed for error details.

Waiting and following can wait indefinitely for **healthy** pending
observations when no [collection deadline](../interfaces/cli.md#limit-the-wait-for-collection)
applies. Apply the same failure budget to a sustained service outage.
[Log readers](logging.md) keep their cursor within the invocation, and
transfers preserve their journals. A foreground worker keeps reconciling
with capped backoff while enforcing lease loss locally. Ctrl+C interrupts
waits, independent of server state.

## Decision table

| Failure boundary | Reconciliation | Safe continuation |
| --- | --- | --- |
| Snapshot interrupted before publication | No uploaded bytes and no committed local identity. Quarantine staging. | Start a new submission. |
| Upload reservation or part reply lost | Replay reservation key or read verified part receipts. | Send only missing bytes. If a reservation key has expired before any possible submission, create a fresh reservation for that snapshot. |
| Acceptance reply lost | Read any saved receipt, else replay the exact canonical body and key **before** checking mutable authorization, version, worker or blob availability. | Recover the original receipt. On proven unattached expiry restore only the original blob identities. A key conflict or run tombstone stops recovery. |
| Alias claimed concurrently | Check the durable namespace under lock. | One winner. The loser creates no upload. |
| Candidate registration, trial or activation reply lost | Replay any outstanding request with its saved key. Inspect durable trial state and the current active version, activation sequence and display name. | Reuse the trial and original activation expectations. Resume serving the current verified release. Report a stale activation conflict and leave a new activation to the author. |
| Claim response lost | Replay the live claim key or enumerate the same worker's assignments on reconnect. | A complete launch history with no intent permits the first launch under the [evidence rules](workers.md#recover-from-a-restored-worker-journal). |
| Worker journal restored or launch history incomplete | Match independently surviving execution evidence to the original assignment. | Resume the verified execution or make the first launch only with proof it never started. Keep unresolved work unknown. |
| Local launch interrupted | Match supervisor, boot, process start and terminal evidence. | Reattach, replay or record unknown. A recycled PID cannot be signalled. |
| External submission response lost | Match original persisted intent, submitter and correlation against authoritative backend evidence. | Attach only to one verified job. Zero or multiple matches stay unknown. Never submit again as a probe. |
| Worker session lost | Fence old writes and reconcile all assignments under a new generation. | When the service reports unknown, submit fresh evidence at the **next** execution revision even when local state has not changed. |
| Cancellation or terminal report response lost | Inspect durable cancellation and execution revision. | Reissue the same request or observation. The actual terminal outcome wins. |
| Log batch or result response lost | Compare acknowledged offset, immutable manifest and server state. | Replay missing records or identical finalization. A conflict requires operator investigation. |
| Collection or export interrupted or the wait budget expires | Reopen the private journal, verify installed bytes and saved ranges. | Resume missing ranges and recreate directories, preserving every differing local file. |
| Lost worker evidence or changed release | Preserve the assignment and all surviving records. | Restore the matching release and use the worker launch evidence rules to resolve the original execution. Keep unknown until proven. |

## Operator reconciliation

Restrict recovery to the recorded owner or an authorized infrastructure operator. Capture service origin, run, worker, assignment, digest, revision, request ID and the original evidence. Restore and verify the backup in a separate location first. Fence previous worker authority and compare the restored binding and release with the service's original assignment before resuming work on that run. Gather surviving [execution evidence](workers.md#recover-from-a-restored-worker-journal) for each affected assignment. Never manufacture a successful result, assign a different worker, change an accepted version or clear an intent to force progress. Record the actor, time, evidence references, action and disposition. Exclude credentials and submitted data from the audit trail.
