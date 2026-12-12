# Sharing and versioning

## Binding and staging

On first share, create a private project binding under a lock, with a cryptographically random 128-bit reference and worker UUID. Reserve it for the authenticated owner. An exact owner retry recovers the reservation. A collision with someone else's reference is a conflict. An account change never takes over a binding. On subsequent starts check the recorded service, owner, worker and active version before resuming.

On restart recover the previously pinned releases and assignments before opening the editable manifest. A broken edit must never obstruct log delivery, cancellation or reconciliation. If the previous release can still serve, retain its lease and report a candidate error.

Validate [publication.json](../interfaces/publication.md) before activation. Copy declared files and fixtures into a new private staging directory, verify the bytes and runtime, derive the [version digest](../interfaces/publication.md#version-identity) and atomically install the immutable release. Recheck a pre-existing release before reuse. Detect substitution during traversal. A changed, unreadable or unsafe tree fails staging.

Send the digest, smoke requirement and public description to the service. It validates the public contract independently, rejects a differing projection for an existing digest, and reserves a version and, if required, a trial UUID. Persist the exact candidate and expected active version for activation. The owner authenticates the worker for [reconciliation](workers.md). When a previous version exists, keep its verified release available during a candidate trial.

## Trial

| Situation | Required action |
| --- | --- |
| No `smoke_test` | Skip execution. Send a null trial at activation. |
| Declared fixture | Create a private trial under its assigned UUID with the same staged release, runtime, default expansion, entrypoint, hooks and verification as a normal run. Use the trial UUID for `TOOL_RUN_ID`. Never admit recipients to a trial. |
| Process started or scheduler receipt uncertain | Recover the persisted trial identity, launch intent, original deadline and workspace. Reconcile before any decision. A restart cannot restart the clock or repeat a possible launch. |
| Successful trial | Compare the finalized output tree against the declared expected fixture byte for byte. Persist the passing identity and digest before sending the owner's attestation. |
| Mismatch, timeout, failure or unknown | Keep the prior activation. Record the evidence and report the failing path or phase. Cancel where supported, retaining uncertain external work for reconciliation. Never publish a timed-out trial on late success. |

The trial waits for a slot under the [parallel job limit](workers.md#parallel-job-limit). Once it has a slot, its 120-second total execution deadline starts before launch and includes external waiting and fetch. Record an absolute UTC deadline and enforce elapsed time while running. An interrupted or uncertain trial keeps its original ID. After confirmed failure, a deliberate new registration with a fresh key gets a new trial UUID, including when a site dependency was repaired and the digest is unchanged. The version ID is stable. A recorded pass is reusable only for the current trial, digest and bound worker. This is a trusted owner's assertion about that host. The service validates the matching trial identity and digest.

## Activation and availability

Activation compares the expected active version (initially null), owner, bound worker, ready lease with `draining: false` and candidate proof in one transaction. Commit display name and active pointer together. A stale comparison fails without mutation. Reconcile a lost reply using the exact key, then read the current pointer. Do not silently displace a newer activation.

The display override never changes the reference or creates a new digest. Each fresh acceptance checks the active pointer again. An accepted run keeps its version and worker, including across restart. Keep every activated release. Unassigned queued work is invisible to the assignment listing, so an empty list cannot authorize local release deletion.

First activation failure leaves an inaccessible reservation. On update failure, keep serving the prior verified version when the worker is healthy, emit a candidate failure diagnostic and leave the display name intact. A worker unable to serve safely must close admission. A new process with a failed candidate can recover the previous active release from the binding. Exit with an error if no usable version exists.

`share --with` issues an invitation only after the requested activation succeeds. Ctrl+C closes admission through [drain or lease release](workers.md#draining-on-shutdown). Lease expiry closes admission if the worker loses contact. The stable share continues to support authorized inspection and access management while offline. Stopping admission is the baseline way to withdraw service. Permanent share deletion is outside this version.
