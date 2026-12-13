# HTTP API and worker protocol

The [OpenAPI 3.1 contract](openapi.yaml) defines every request, response, parameter, operation ID and security scheme. This document defines their behavioral constraints. All paths below are relative to the configured HTTPS origin plus `/api/v2`. A typical request is `GET https://enumeray.example.org/api/v2/me`. API revision 2 and publication format revision 1 are independent.

## Wire conventions

* Use `Authorization: Bearer …` over authenticated TLS. Reject credentials in URLs, cookies and multiple authorization headers. Never forward a bearer to another origin. Return `Cache-Control: no-store` on all responses. Redact authorization, invitation bodies, credentials, log bytes, parameters and file contents from transport diagnostics.
* Bodies are UTF-8 `application/json` except byte parts and file reads, which use `application/octet-stream`. Reject duplicate keys, undeclared properties and query parameters, malformed or unsafe numbers, unsupported media and unexpected bodies. Limit each incoming JSON body to 32 MiB and the canonical effective parameter object to 1 MiB. Empty-body operations take zero bytes. A `204` has no response body.
* Use the exact field names and lower-case IDs in the contract. Timestamps are UTC RFC 3339 strings ending in `Z`. Never infer execution order from UUIDs or client clocks. SHA-256 values are 64 lower-case hex digits. See [paths and inventories](inputs-outputs.md#paths) for rules beyond the schema.
* Preserve status, structured error code, request ID and optional input pointer. Human messages can change. Return no storage URLs, host paths or secret material in errors. Apply the [retry rules](#replay-and-concurrent-mutations) to connection loss before interpreting it as failure.

## Principals and scopes

[Sign-in](configuration.md#session-protocol) uses the configured OIDC issuer.
Device authorization, refresh and issuer revocation happen there. The service
validates the [issuer profile](configuration.md#issuer-requirements), including
token type, signature, issuer, service audience, time bounds, client ID,
subject and verified email. Reads and resource mutations require the
matching enabled account and its current verified address. Apply the
bootstrap and synchronization rules below to `PUT /me`. Require the scopes
named in `x-user-scopes` and the resource checks below.
Each alternative in OpenAPI `security` is a separate authentication mechanism.

| Principal | Scope | Authorized operations and resource boundary |
| --- | --- | --- |
| Owner | `shares:manage` | Reserve or recover the owner's share, register and activate its versions, manage recipients and issue its worker token. |
| Owner or recipient | `shares:read` | Redeem a valid invitation as its intended recipient. List published shares and describe published versions as their owner or current grantee. |
| Submitter | `runs:write` | Stage own inputs and submit to accessible shares. Request cancellation of one's own accepted runs. |
| Submitter | `runs:read` | List and inspect own retained runs, and read their accepted input metadata, logs and output bytes. |
| Bound worker | `Worker` scheme | Lease, claim and reconcile work for exactly one share. Read assigned inputs and upload logs and outputs under that assignment. Check staged-release reclamation for the bound share. |

The worker uses a short-lived `enumeray-worker` audience credential, never the owner's bearer. A worker ID alone grants nothing. Worker tokens cannot access user or management operations. User tokens cannot call `/worker/*`. Shared file endpoints authorize the relevant user scope **or** a worker token and the active `X-Lease-Id`. Recheck resource ownership on each part, continuation and download. A share owner has no general HTTP access to recipients' run records. The author's machine necessarily sees the work it executes.

### Self-service account

| Method and path | Request and successful response | Required effect |
| --- | --- | --- |
| `PUT /me` | Empty → `201 Account` or `200 Account` | Create the eligible issuer subject's account or synchronize its verified address. Return the same account UUID on repeat. |
| `GET /me` | Empty → `200 Account` | Read the enabled account UUID, current verified email and effective scopes. |

Only `PUT /me` can bootstrap a missing account using a valid user access
token. The service assigns the account UUID once under the unique
`(issuer, subject)` binding. It obtains the normalized address from the
verified access token using the [mailbox rules](#invitations). All eligible
subjects can create their own account. Share access still requires ownership
or a grant.

Under the account lock, save the verified address and its token issuance
time (`iat`). Advance that timestamp on a newer valid observation, including
an unchanged address. Reject a different address from an older or equally
recent token. An older token with the current address may return the account
without changing it. An address already bound to another enabled account
fails without changing either account. Respond with `403 forbidden` and a
sign-in or verified-address recovery message, without disclosing any other
account. An explicitly disabled account fails every user call, including
`PUT /me`. Repeated or concurrent sign-ins produce one UUID. Synchronizing
email keeps the same ownership, grants and retained-run authorization.

## Publish and grant access

| Method and path | Request and successful response | Required effect |
| --- | --- | --- |
| `GET /shares` | `cursor`, `limit` → `200 SharePage` | List published shares the signed-in account owns or has a current grant to access. |
| `PUT /shares/{share}` | Empty → `200 ReservedShare` | Reserve the locally generated random reference or return the owner's existing binding. Return its active version and activation counter from one observation. Persist the reference before the first call. A collision with another owner returns `409 share_conflict`. |
| `POST /shares/{share}/versions` | `Candidate` → `201 Version` | Validate the public contract and register the staged digest. Return the version and, when needed, a trial ID. |
| `POST /shares/{share}/versions/{version_id}/activate` | `Activation` → `200 Description` | Atomically compare the active pointer and activation counter, check the lease and publish the version for claims. A replacement can make an unready lease ready in the same commit. |
| `GET /shares/{share}` | Optional `version_id` → `200 Description` | Return the active or explicitly selected previously published contract with the publisher identity. Hide unactivated candidates. Only the claimable active version with `draining: false` reports `online: true`. |
| `POST /shares/{share}/invitations` | `Recipient` → `201 Invitation` | Issue a fresh private file for one address. |
| `POST /shares/{share}/redeem` | `Redemption` → `200 Access` | Consume the token and grant access to the matching verified account. |
| `GET /shares/{share}/access` | `cursor`, `limit` → `200 AccessPage` | List unexpired invitations and live grants by original normalized address. |
| `POST /shares/{share}/revoke` | `Recipient` → `200 Access` | Revoke the grant and outstanding invitations by that address, including an already absent record. |

### List accessible shares

`GET /shares` requires `shares:read`. Include a share with an active
published version when the caller owns it or has a current grant bound
to their verified account UUID. Include offline shares. Pending invitations
and unpublished reservations are outside the list.

Snapshot the eligible references in ascending reference order on the first
request. Scan up to `limit` snapshot references per page under the
[pagination rules](#logs-and-pagination). For each page, read current
authorization, active publication, display name, publisher and lease
availability in the same service observation. Skip entries that no longer
qualify and advance past them even when the page is empty. Shares first
published or granted after the snapshot appear in a fresh listing.

Each `ShareSummary` contains the reference, current name, publisher and
`online` for the active version, using the same availability rule as
`GET /shares/{share}`. Authorize subsequent description reads and
submissions independently of the listing.

### Publisher identity

In each `Description` and `ShareSummary`, populate `publisher.user_id` and
`publisher.email` from the share owner's stable account UUID and verified
email stored by the service. The publisher comes from the same owner binding
for every version. A fresh authorized read returns the owner's latest
recorded verified email without a new activation.

Apply the share's description authorization to these fields. Return them only
to the owner or a current grantee. A pending invitation alone confers no
description access. Hide the identity in denials for unrelated, unredeemed and
revoked callers using the same private-resource error rules as for the share.
Accepted run details use the [publisher recorded at acceptance](#publisher-on-an-accepted-run).

### Candidate activation

Send only `digest`, `smoke_test` (boolean), public `description`, `inputs`,
`outputs`, `can_cancel` and `execution_budget_seconds`. Use null for an
unconfigured budget and require cancellation support for a configured one. Validate the [publication projection](publication.md), including semantic checks on defaults and slots. A digest already registered in this share must have the same contract or registration fails with `409 digest_conflict`. Reuse its version ID. Replaying a registration key returns the original trial ID. A deliberate new registration after a confirmed trial failure can allocate another trial ID. Only the current registration for that candidate can attest its trial. Never resolve an uncertain trial by allocating another ID.

The owner compares [the staged smoke trial](publication.md#smoke-trial) locally. Supply `trial: null` when undeclared. Otherwise require `trial_id`, the same `digest` and `outcome: "passed"`. This is a trusted owner's attestation. No program, test data, scheduler command or trial result bytes enter this API.

Use the `active_version_id` and `activation_seq` returned together in
`ReservedShare` as `expected_version_id` and `expected_activation_seq`.
A reservation starts with a null active version and sequence 0. Read the
pair before preparing the activation and preserve it through staging and
trial. Recovering a reservation returns the current pair.

The bound host serializes staging and activation with [local release
reclamation](../behaviour/sharing.md#reclaim-staged-releases). Send a fresh
activation only after verifying the presence of the exact staged release
on that host.

For a fresh activation, check the owner, candidate, trial, `worker_id` and
live `lease_id` with `draining: false`. Compare both expected publication values
under the share lock in the same transaction. On either mismatch return
`409 version_changed` with `retryable: false` and leave the publication
untouched. Return `409 stale_lease` for a stale generation, `409 share_offline`
for a draining lease or `409 trial_required` for missing or superseded proof.

Ordinary activation requires `ready: true` on that lease. For
`open_admission: true`, require a live unready lease, an existing active
version and a different candidate. This is the bound host's attestation
that it reconciled prior assignments and verified the candidate's staged
release and runtime while the active release is unavailable. An incompatible
readiness or replacement request fails with `409 invalid_transition`.

Commit the version, display name and incremented `activation_seq`, and add
the selected version to the lease's claimable set in the same transaction.
For `open_admission: true`, also set `ready: true`. The existing unready
lease had an empty set, so the replacement is the first claimable version.
An exact activation replay returns its previous response and preserves the
current lease state and claimable set.

Increment the sequence by one for every newly committed activation, including a rollback
and a display-name change on the same version. Candidate registration, lease
changes and successful replays leave the counter unchanged. Return
`409 invalid_transition` if an increment would exceed the wire range. Carry
out any requested invitation separately after successful activation.

### Invitations

Before transmission the client strips outer ASCII spaces and tabs, validates one ASCII mailbox of at most 254 bytes, then lowercases both parts. The service validates and lowercases the mailbox independently. Compare the verified address by the same rule. Preserve plus tags and periods. A grant belongs to the account UUID. A later address change leaves the grant and original revocation key intact. Reject reassignment of an already granted address until the owner revokes it.

Generate 32 cryptographically random bytes encoded as unpadded base64url. The private file contains exactly `schema_version` (1), normalized `service` origin, `share`, `email`, `token` and `expires_at`. It expires after seven days. A new invitation rotates its predecessor. Keep a token verifier and, for up to 24 hours, a separately encrypted replay envelope accessible only to the same authenticated issuer and operation key. Discard the envelope immediately on redemption, rotation, expiry or revocation. A fresh key can replace a lost pending file. The recipient checks service and share locally and submits only `{"token":"…"}` to the configured origin. Never place the secret in a CLI argument or URL.

Redemption is atomic and single-use. After a lost reply the same account presenting the same consumed token while its grant is active can recover that grant. Another principal, a revoked grant or a rotated token cannot redeem it. Serialize revocation with activation of access and with fresh submissions. Revocation prevents new admission and new access to the interface. An authenticated submitter retains own accepted-run rights through retention.

## Submit, list, inspect, cancel and follow

| Method and path | Request and successful response | Semantics |
| --- | --- | --- |
| `POST /runs` | `Submission` → `201 Receipt` | Require a durable `Idempotency-Key`. A successful replay returns the original acceptance receipt. |
| `GET /runs` | `cursor`, `limit` → `200 RunPage` | List the signed-in submitter's own retained runs across shares. |
| `GET /runs/{run_id}` | Empty → `200 Run` | Current observation with its revision, outcome, cancellation, times, log closure, nullable final manifest and recorded expiry. Poll this resource for collection. |
| `GET /runs/{run_id}/inputs` | Empty → `200 AcceptedInputs` | Read the original submitter's accepted parameter values and input inventory metadata. |
| `POST /runs/{run_id}/cancel` | Empty → `200 Run` | Atomically request cancellation or return its current disposition. |
| `GET /runs/{run_id}/logs` | `cursor`, `limit`, `stream`, `wait` → `200 LogPage` | Ordered history or bounded long poll. |

Validate required parameters, materialize missing defaults and enforce [the closed declarations and inventory](inputs-outputs.md). Bind every file to the caller, share, version, byte count and hash. Within the acceptance transaction recheck the owner or active grant, exact active version, its claim eligibility under the unexpired lease with `draining: false` and verified object availability. Apply the current [input byte limit](../behaviour/transfers.md#input-byte-limit) and [waiting-run limit](../behaviour/runs.md#waiting-run-limit) in the same transaction before attaching files. Pin the version, worker, share display name, publisher identity, effective output byte limit, parameters and blob references before acknowledging. The initial receipt has `state: "queued"` even if execution has since completed.
For a valid fresh submission at the waiting-run limit return `409 queue_full` with
`retryable: true`. The description's `online` field reports the lease's
availability. The service applies due [unclaimed run closures](../behaviour/retention.md#unclaimed-runs-during-worker-outages)
before checking waiting capacity at admission.

`GET /runs` requires `runs:read`. Bind the list to the authenticated account's
immutable submitter ID in this service. Include only that account's retained
accepted runs, including runs whose share is offline, has changed version or
has revoked the submitter's grant. Sort by descending `accepted_at`, then
descending `run_id`. Snapshot summaries on the first page under the normal
[pagination rules](#logs-and-pagination). Omit runs that expire before a page
is returned and advance the cursor past them, even if a page has zero items.

Each `RunSummary` includes the share reference and its display name at
acceptance, the pinned version, the run ID, acceptance time, state,
`result_ready`, recovery and the recorded retention deadline. `result_ready` is true exactly when
the snapshot has a finalized result, including an empty or incomplete one.
Apply due unclaimed run closures when taking a fresh listing snapshot.
Use `GET /runs/{run_id}` for the current observation and manifest before
collection. Listing is read-only and carries no input records or output
manifests. The submitter rule still applies on every run and blob read.

Every `Run`, including a `Run` embedded in a worker response, carries the
service's [observation revision](../behaviour/runs.md#observation-order).
Read the revision and the full observation from the same committed snapshot.
Treat an exhausted revision range as `500 internal_error` and preserve lease
fencing.

A pre-assignment cancellation atomically excludes claim, sets `state: "cancelled"` and `cancellation: "confirmed"`, closes logs and finalizes `{"complete":false,"entries":[]}`. After assignment, record `requested` durably when cancellation is supported. Preserve `requested` through worker outages. Reports of cancellation set `confirmed`. A competing success or failure sets `superseded`. An assigned job without cancellation support reports `unsupported` and rejects cancellation with `409 cancellation_unsupported`. A repeated request for a terminal run returns its actual state. `none` means no recorded request or disposition.

A missing start time remains `null`. A confirmed terminal state has `finished_at`. Once final, the execution outcome cannot change. A `null` result means the final inventory is pending while delivery can still recover. After recovery closure it means the inventory is unavailable. A non-null empty result is final. A failed or cancelled run can retain verified partial files. A successful process can also have an incomplete result. A transport outage cannot establish that the job stopped.

### Publisher on an accepted run

During fresh admission, read the share owner's stable account ID and
verified email from the service account record. Store both with the
accepted run in the same commit as its version pin. The service derives
the publisher from the share binding. Submission callers supply only
the existing `Submission` fields.

Return those stored values as `Run.publisher`, including for assignments
under the normal worker authorization. Later account email updates and
share changes leave the recorded identity fixed. Use the existing
accepted-run authorization for submitter reads, including after grant
revocation, through the recorded retention deadline.

### Description on an accepted run

Return `Run.description` from the immutable published contract of the run's
pinned version. Preserve the text and line breaks. Use an empty string when
the author omitted the description. Serve it with the Run observation under
the existing accepted-run authorization through the run's retention deadline.

### Accepted input metadata

`GET /runs/{run_id}/inputs` requires `runs:read` and the run's immutable
submitter account ID. The submitter can read it in any execution state
through run retention, including after grant revocation or supersession.
Return `404 not_found` for foreign or unknown runs and `410 run_expired`
to the original submitter at expiry.

Return the run ID, the pinned version ID and the effective parameters saved
at acceptance, including defaults resolved by admission. Project the accepted
input entries in their original normalized path order. Include directory
entries and each file's relative path, byte count and SHA-256. Apply the
[ordinary input inventory rules](inputs-outputs.md#inventory-and-finalization),
including the exclusion of the generated `parameters.json`. File metadata
contains just `kind, path, size, sha256`. Read the accepted values and
entries from one committed view with the run's ownership and expiry check.
Serve the response from stored metadata without accessing input contents.

## Outbound worker

All calls originate at the host. A signed-in owner obtains a worker credential. The worker presents that credential and its live `X-Lease-Id` for assignments, transfers and reclamation checks. The lease acquisition body supplies its own ID. The service fences stale generations at commit, including long polls completing after lease expiry.

| Method and path | Request and successful response | Semantics |
| --- | --- | --- |
| `POST /shares/{share}/workers` | `WorkerBinding` → `201 WorkerCredential` | Owner only. First call binds the worker UUID permanently to this share. Issue a 15-minute bearer. |
| `PUT /worker/lease` | `LeaseRequest` → `200 Lease` | Establish a fresh generation, renew it, change readiness or close admission for a drain. |
| `DELETE /worker/lease` | Empty → `204` | Release the lease and fence this generation. Safe to repeat without affecting a successor. |
| `GET /worker/versions/{version_id}/reclamation` | Empty → `200 ReleaseReclamation` | Check whether a previously published release can be reclaimed. Require the bound worker's live lease. |
| `GET /worker/assignments` | `cursor`, `limit` → `200 AssignmentPage` | Recover a stable snapshot of unfinished retained assignments, including terminal runs with open logs or a pending result. Read the recovery disposition before acting. |
| `POST /worker/claim` | Empty, optional `wait` → `200 Assignment` or `204` | Claim one pinned run or report no work. Use a fresh key for each new poll. |
| `GET /worker/assignments/{run_id}` | Empty → `200 Assignment` | Check assignment identity, next revision and log position, current result and cancellation. |
| `PUT /worker/assignments/{run_id}/execution` | `ExecutionReport` → `200 Assignment` | Record one ordered observation under the immutable assignment. |
| `PUT /worker/assignments/{run_id}/logs` | `LogBatch` → `200 LogAck` | Append an ordered batch or seal both streams after termination. |
| `PUT /worker/assignments/{run_id}/result` | `Result` → `200 Result` | Finalize a terminal run's complete or incomplete verified inventory. |

### Lease and recovery sequence

1. Hold the exclusive host lock. Load the saved worker binding. Issue or renew its credential as the authenticated owner. Losing this response permits another issuance for the same worker. Token renewal changes neither the assignment nor the lease. A different worker ID fails `409 worker_bound`. Loss of the owner's authority fences the worker.
2. Persist a fresh random UUID as `lease_id`. Acquire with `ready: false`. At most one unexpired generation exists per worker. Renew the same generation every 20 seconds. A successful renewal sets expiry 60 seconds after server commit. Serialize renewals and readiness changes. A different live generation conflicts. A closed or expired ID can never be reused.
3. Before becoming ready, page through all assigned work and reconcile it with the local journal and [execution evidence](execution.md). Include scheduler jobs and work pinned to older versions. Read or repair existing assignments while recovering. Hold new claims and admission. Recover release digests and quarantine uncertain launches. If the lease is lost during normal service, reacquire from the beginning. During a drain, follow the shutdown protocol.
4. When reconciliation is complete, report readiness and the verified
   versions under the same lease. Use [replacement activation](#candidate-activation)
   to open a different version from an unready lease. Renew independently
   of long polls, execution and byte transfers. Releasing or losing the lease
   closes admission and fences future service writes. Loss of claim eligibility
   opens [recovery for unclaimed queued runs](../behaviour/retention.md#unclaimed-runs-during-worker-outages).
   Existing assignments stay bound to the original execution.
5. On shutdown [drain or detach](../behaviour/workers.md#draining-on-shutdown), then close the lease and preserve evidence. If release cannot reach the service, expiry supplies the bound. A restarted process uses a new generation after the prior one closes. A stale call returns `409 stale_lease`. Never rely on a client's clock or an old success response as launch permission.

### Report claimable versions

For a fresh lease, require `ready: false` with `ready_versions` omitted.
Start with an empty set. A matching acquisition replay renews the lease
and returns its current readiness and set.
On the matching live lease, `ready: true` requires `ready_versions`, the
complete set of published versions whose staged bytes and runtimes the
worker has verified. Require the active version in the set when one exists.
For first publication the set is empty until activation. To close admission
and clear the set on a live lease, send `ready: false, ready_versions: []`.
Reject foreign, unknown or unpublished version IDs in the set with
`404 not_found` and an invalid
readiness transition with `409 invalid_transition`.

Omit both fields on ordinary renewals and drain requests. These requests
preserve readiness and the claimable set. Return `ready_versions` sorted by
version UUID in every `Lease` response. A version is claimable only while
listed on its bound worker's live ready lease. The set governs new claims.
Existing assignments use their original pins and normal lease checks.

The worker serializes explicit availability updates and activations.
Confirm a pending change before sending a different change. If a
superseded request could still write to the lease, fence that generation
before changing readiness or the set under a successor. Heartbeats may
continue while an activation reply is outstanding.

### Inspect staged release reclamation

Read the published version, share's active pointer, current worker lease
and pending run pins in one service decision serialized with activation
and admission. Return `reclaimable: true` only if the version is inactive
and every accepted run pinned to it has settled service delivery or had
its recovery closed. Count unassigned queued work. A pin with null
`expires_at` is still pending. Retained metadata and files from a run
with a recorded expiry can coexist with reclamation.

Return the version ID, its recorded digest, the checked lease ID and
the decision. Return `409 stale_lease` when the authenticated worker's
lease is fenced. Return `404 not_found` for an unknown, foreign or
unpublished version. Use the response only for the local
[reclamation attempt](../behaviour/sharing.md#reclaim-staged-releases)
that requested it.

### Configure the waiting-run limit

The bound worker can set the share's saved `max_queued` in the
`PUT /worker/lease` acquisition request with `ready: false` and the drain
flag omitted. An integer sets the [limit](../behaviour/runs.md#waiting-run-limit).
Explicit null clears it. Omission uses the saved setting, initially null.
Validate the worker binding and lease generation, and commit the setting
and new lease together before becoming ready. Every successful lease
response includes the effective `max_queued`.

After a lost acquisition reply, repeat the saved request with the same
lease ID. A matching setting on that live generation renews it and reports
its current readiness and drain state. A different setting on a live
generation returns `409 invalid_transition` with `retryable: false`.
Renew and change readiness with `max_queued` omitted after acquisition
is confirmed. Closing a lease preserves the share's saved limit.
A closed or expired generation returns `409 stale_lease`.

### Configure input and output byte limits

The bound worker sets `max_input_bytes` and `max_output_bytes` on lease
acquisition with `ready: false` and the drain flag omitted. Each setting
is an integer in bytes from zero through 1 TiB. Explicit null restores
the 1 TiB default for that direction. Omission uses its saved setting,
initially null. Save the overrides on the share independently of the
active version. Use the same acquisition, fencing and matching replay
rules as for the [waiting-run limit](#configure-the-waiting-run-limit).
For replay compare each supplied override with its saved setting,
including null. The worker may supply any combination of the three
limits. Commit them together with the new lease. Normal renewals omit
all three settings.

Return the effective numeric byte limits in `Lease` and every authorized
`Description`. Read both with the current share facts used by the
description, including when the share is offline. Apply the current input
cap to fresh admission and record the effective output cap with that
acceptance. Previously accepted runs retain their recorded output cap,
inputs and receipt.

### Close admission for a drain

A new lease starts with `draining: false`. A `PUT /worker/lease` carrying
`draining: true` sets the flag for the bound worker's live generation as
part of renewal. Require a live matching lease ID for this request, otherwise
return `409 stale_lease`. The response includes the committed flag. Repeating
the request is safe. Renewals omitting the field preserve the flag, including
renewals racing the transition.

Serialize the transition with fresh submission and activation commits on the
same lease. A first acceptance committed before closure remains queued or
assigned as usual. An exact keyed replay can still recover that receipt.
While draining, authorized fresh submissions for the active version and fresh
activation attempts under this lease fail with retryable `409 share_offline`.
Authorized descriptions report `online: false`. Read, cancel and collect
operations for accepted runs retain their normal authorization.

The flag preserves claim eligibility and assigned work under the normal
live-lease checks. Under a ready draining lease, a fresh claim returns
`204` only when there is no unassigned queued work after due closures.
If the poll ends with only unavailable versions in the queue, return
retryable `409 share_offline` with a diagnostic that queued runs are
waiting for their releases. Keep the drain open while the worker waits.

### Assignment and observation

Claim serializes with pre-assignment cancellation and [unclaimed run closure](../behaviour/retention.md#unclaimed-runs-during-worker-outages). Apply due closure before selecting work. Only queued runs pinned to the
versions in the live ready lease's claimable set are eligible. Select the
oldest eligible run in ascending `accepted_at, run_id` order and create one
immutable `assignment_id`. Return that identity, the current `run`, immutable effective `submission`, release `digest`, execution `revision` and `next_offset`. Reinspect the assignment before acting on a recovered or repeated claim. A recovery-closed assignment cannot authorize a launch. The worker must check its binding, pinned digest and inputs, persist launch intent and reconcile any previous intent before deciding to launch. A lost claim or launcher reply grants no authority to launch twice.

Start the assignment's worker revision at zero. An execution report uses
the next consecutive worker revision. Accept an identical repeat as a read
of current state. Reject gaps, changed history and transitions outside the
[execution state rules](../behaviour/runs.md#execution). A live worker's
`queued` report after `running` attests that the
[original external job is pending again](execution.md#requeued-external-jobs).
Use the same report fields and assignment revision sequence. Preserve known
start evidence, the saved execution deadline and any cancellation request.
Keep `finished_at` null for a queued report.

`unknown` can resolve to confirmed queued, running or terminal evidence.
Leave `started_at` null when a start cannot be established. For state-only
external completion, use the first authoritative terminal observation as
`finished_at` when no trustworthy end time is available. Service-generated
uncertainty after a lease loss preserves the worker revision. Evidence
resolving it must advance the revision even when the observed state matches
the last worker report.

After the program and optional fetch complete, upload eligible outputs for this assignment. The service verifies the terminal observation, paths, ownership, file lengths, checksums and [completeness rules](inputs-outputs.md#inventory-and-finalization) before committing a result. Identical retries return the stored result. A conflicting replacement fails `409 result_final`. Publishing a result and closing logs may finish in either order. The worker can recover delivery until both are committed or recovery closes.

### Record a budget expiry

Return the pinned version's budget duration in `Run.execution_budget`.
Use null for an unconfigured budget. Compute and persist its UTC deadline
with the first accepted running report under the [execution budget rules](../behaviour/runs.md#execution-budget).
The deadline and the budget request time are part of the ordered Run
observation. Use null for each until it is recorded.

When the budget is due, the worker uses the next ordered
`ExecutionReport` with `budget_expired: true`, the evidenced execution
state and its existing start evidence. Check the live lease and apply the
usual assignment replay and recovery rules. For a fresh report, validate
the next revision, require nonterminal stored and reported states, and
compare the recorded deadline to database time under the run and assignment
locks. An unconfigured, premature or terminal request fails with
`409 invalid_transition` without consuming a revision. On a premature
report, reinspect the assignment and check the same deadline again with
bounded backoff.

On the first valid expiry report, set the ordinary cancellation
disposition to `requested` and record `execution_budget.requested_at`
from service time. Coalesce with any pending cancellation and preserve
the first budget request time on later reports and exact replays. Return
the committed observation before the worker delivers cancellation to the
original execution. Normal
cancellation and terminal evidence rules govern the final disposition.

## Logs and pagination

* `limit` is 1–100, default 100. Access, share, run and assignment listings snapshot their authorized rows or references on the first request. Return `next_cursor: null` at the end. Bind every opaque cursor to caller, resource, filters and worker generation where applicable. A list snapshot expires in 15 minutes. On `410 cursor_expired` restart the list and deduplicate by identity. Recheck authorization on each page. For assignment pages stop before the next item would exceed 16 MiB of serialized response data. Always return at least one item when available, even if it alone exceeds that soft target. An invalid or foreign cursor yields `400 invalid_cursor`.
* Log `offset` starts at zero and increases by one per record across stdout and stderr. Encode 1–65,536 bytes per record as standard padded RFC 4648 base64. Up to 100 consecutive records fit a batch. Accept exact duplicate prefixes, reject gaps or changed data and append only the unseen suffix atomically. `next_offset` is the first uncommitted record. `close: true` seals both streams only after a terminal observation. It can accompany the last records or an empty batch. Repeat a lost close safely.
* The combined log budget is 1 GiB of decoded payload. Reserve the final 30 bytes. If another byte would exceed the ordinary budget, split the data at the boundary, emit a final stderr record containing exactly `[enumeray: log limit reached]\n` with one LF, and set `truncated_at` in that batch to the marker's global offset. The service checks the limit and marker before committing the flag. Keep draining program pipes while discarding excess. Reject further appends beyond the marker. Closing remains explicit. Acknowledgements and pages report `truncated_at` as that offset or `null`. A program printing this text by itself sets no flag.
* `GET /runs/{run_id}/logs` defaults to `stream=all` and `wait=0`. Capture a high-water offset at the first page. `next_cursor` identifies both the next scanned offset and this boundary, even for an empty page. A filter may skip offsets. Set `snapshot_end` after scanning to the boundary. Finite readers stop there. A following reader presents that cursor again to open the next bounded snapshot. `closed` means no later matching record remains and either both streams are sealed or recovery is closed. Log cursors live as long as their retained logs.
* A poll with `wait=1` through `25` waits up to that many seconds for new
  matching logs, stream or recovery closure, or a claimable run. Return an
  empty `200 LogPage` at timeout. For claims, apply the same empty and drain
  rules at timeout as at any other poll completion. Record each processed
  page's cursor only after consuming its records. On reconnect use the last consumed cursor and deduplicate offsets.

## Transfer protocol

| Method and path | Request and successful response | Semantics |
| --- | --- | --- |
| `POST /uploads` | `UploadRequest` → `201 Upload` | Reserve one file's blob and upload IDs after checking its authorized target, size, digest syntax and storage quota. |
| `GET /uploads/{upload_id}` | Empty → `200 Upload` | Read ordered verified part receipts, state and expiry for recovery. |
| `PUT /uploads/{upload_id}/parts/{part}` | Octets and `X-Part-SHA256` → `200 Part` | Write one numbered part or verify the exact prior receipt. |
| `POST /uploads/{upload_id}/complete` | Empty → `202 Upload` or `200 Upload` | Seal a complete set. Poll `GET` while verifying. Only `verified` is attachable. |
| `GET /blobs/{blob_id}` | Optional `Range` → `200` or `206` octets | Deliver immutable input bytes to the assigned worker or finalized result bytes to the submitter. |

1. Select an `input` target with `share, version_id` under an authorized submitter or an `output` target with `run_id, assignment_id` under the assigned worker. Scope each reservation to that principal and target. Verify access again before attachment. A matching checksum does not grant access to another caller's object.

   A fresh reservation for a file exceeding its applicable hard cap returns
   `413 limit_exceeded` with the effective bound and no reservation. If a legal reservation
   temporarily cannot fit in the account or deployment storage budget,
   return retryable `503 unavailable` with `Retry-After` and create no
   reservation. Apply the same retryable response to temporary bulk
   concurrency pressure. For request-rate throttling return `429 rate_limited`
   with `Retry-After`. Keep the saved work and retry the original operation
   under the [retry policy](../behaviour/recovery.md#retry-policy). Diagnostics
   identify the applicable policy and next action without revealing other
   accounts' usage.
2. Use fixed 16 MiB parts, numbered 1–10,000. The final part contains exactly the remaining bytes. Empty files have zero parts and still require completion. Enforce at most 167,772,160,000 bytes per file, 10,000 entries including directories and 1 TiB per direction per run. Parts can arrive out of order. Verify each length and SHA-256 before acknowledging. Repeating identical bytes is safe. Conflicts return `409 part_conflict`. Check the per-file bound and quota at reservation and the full inventory limits at run admission or result finalization. A bound exceeded at these stages returns `413 limit_exceeded`. The worker applies [aggregate output selection](../behaviour/transfers.md#apply-aggregate-output-limits) before proposing a manifest. Result finalization atomically checks the complete submitted inventory against the run's recorded output byte limit before making any attachments. See the [limit checks](../behaviour/transfers.md#limit-checks).
3. On completion reject missing parts, freeze the set and verify the full object size and SHA-256. A mismatch fails `422 digest_mismatch`, invalidates the corrupt payload and permits a fresh transfer against the same immutable reservation. Polling a failed verification returns that error. Repeat completion safely after any lost reply. Open transfers expire after 24 hours of inactivity. Only committed part writes extend that window. Verified unattached blobs expire seven days after verification. An attached object follows its run's retention.
4. For an ambiguous submission, replay `POST /runs` first. A committed request wins even after the initial upload expiry. On `410 blob_expired` with no acceptance, reserve a new upload using a fresh transfer key and `restore_blob_id` for the retained reservation. Require the exact owner, target, size and digest. Reject an attached or mismatched reservation. Restore the original blob ID, verify the frozen bytes again and retry the unchanged run request. An expired upload ID alone does not establish run failure.
5. For a full download require `200`. For `Range: bytes=START-END` or `bytes=START-` require `206`, inclusive `Content-Range` with full size, `Content-Length` and the expected full-file `X-Blob-SHA256`. Clip an oversized end to the final byte. Reject multiple ranges, invalid bounds and starts past the file with `416`. A zero-byte file uses a full read. Verify the reassembled file before installing. The [transfer specification](../behaviour/transfers.md) governs local snapshots, conflicts and resumable writes.

Keep run bytes, outcome and log cursors through the configured
[retention deadline](../behaviour/retention.md#run-retention).
`Run.expires_at` is recorded when delivery settles or recovery closes.

On [recovery closure](../behaviour/retention.md#automatic-recovery-closure),
return `409 recovery_closed` with `retryable: false` for authorized new
run mutations, including worker reports, log appends, result finalization
and write operations on output uploads for that run. Preserve authorized
reads of retained details, finalized outputs and the committed log prefix.
Return the original receipt on a valid retained submission replay, and
the current observation when cancelling an already terminal run.
After expiry return `410 run_expired` to the authorized principal and
retain the permanent acceptance tombstone.

## Replay and concurrent mutations

The OpenAPI `Key` parameter marks operations requiring an `Idempotency-Key` UUID. Generate a random UUID per logical call and persist it before sending. Key scope is service, authenticated account or worker, and operation ID. Fingerprint the method, concrete target, query, principal and original body using RFC 8785 canonical JSON and HMAC-SHA-256 with a service-held key. Keep the key version needed to compare retained tombstones across rotation. Include a claim's lease ID. Transfer recovery on a replacement lease still addresses the original worker and assignment. Never include a bearer in a fingerprint or store invitation tokens in plaintext. For JSON-free calls use an explicit empty-body marker distinct from `{}`.

Serialize contenders for the same key. Equal fingerprints observe one committed mutation and its original successful status and body. A concurrent call can receive `409 in_progress` to retry. A changed target, body or control field under a committed key returns `409 key_conflict`. Validation and availability failures leave no successful mutation. A definitive key conflict never justifies silently retrying with a different key.

| Operation | Replay lifetime and recovery |
| --- | --- |
| `submitRun` | Preserve the key for the account's lifetime and keep a non-reusable tombstone on account deletion. While retained, authenticate the submitter and return the original `201` before checking current grant, version, lease or unattached upload expiry. After retention return `410 run_expired`. Never create a replacement run from that key. |
| `registerVersion` | Keep the small receipt for the share's lifetime. Recover a lost trial ID with the original key, even after 24 hours. An old receipt cannot revive a superseded trial. Reuse an active digest's persisted matching passing proof for restart or rename. |
| `inviteRecipient` and `redeemInvitation` | A valid replay must still represent the live invitation or grant. A consumed token can identify its original grant for as long as that grant is live. A consumed or revoked invitation cannot be reissued through replay. After the invitation replay window, rotate an outstanding invitation deliberately. Recover a still-live grant as its bound subject. |
| `activateVersion` | Replay for 24 hours after commit. Recheck authorization and lease fencing, then return the stored response before testing the current version and sequence. A replay returns the original outcome and leaves the current publication and counter intact. After expiry inspect the current owner state and reconcile before any fresh activation. |
| `revokeRecipient` | Replay for 24 hours after commit. After expiry inspect the current access list and reconcile before any fresh operation. |
| `reserveUpload` | Replay for 24 hours subject to current authorization and fencing. Recover from the saved upload ID before issuing another key. |
| `claimAssignment` | Replay for 24 hours under the original authorized lease. After a lease change, reconcile from the assigned-work listing before making a fresh claim. A cached claim can never authorize a second launch. See [empty claim replies](#empty-claim-replies). |

Unless given a longer lifetime above, discard protected reply bodies after 24 hours. Preserve non-reusable key tombstones except for [empty claim records](#empty-claim-replies) eligible for reclamation. An expired reply returns `410 key_expired`. Intentional retries after ambiguous failures retain the exact key. PUT operations use their resource identity, revision or offset. Lease renewals extend the same generation. Cancellation, upload completion and lease release are intrinsically repeatable. Worker credential issuance can safely mint a replacement.

### Empty claim replies

Commit a claim's empty `204` outcome with its request fingerprint and
original lease ID. An exact retry within the replay lifetime on the
authorized lease returns that `204`, even if work is now queued. The
reply describes the original poll. A fresh poll uses a fresh key.

A retry carries the saved key and its original `X-Lease-Id`. Validate
that lease for the calling worker before resolving the replay or
selecting work. A request bearing a fenced lease returns
`409 stale_lease` whether or not its reply is still recorded.

Keep the empty claim record, reduced to a tombstone after reply expiry,
while the original lease can still be used. Reclaim it automatically
once the service records permanent lease closure, including on release
or expiry. Retain the closed lease identity. A claim that commits an
assignment follows the normal replay and tombstone rules.

## Error contract

Responses outside the success codes in OpenAPI carry `Error`, including an opaque `request_id` UUID. Apply checks in this order.

1. Enforce transport, routing and body size limits, authenticate and check operation scope. Reject a malformed route or framing before reading an unbounded body.
2. Check request syntax, cursor binding and key shape. Hide foreign private resources. For a valid submission key belonging to this authenticated principal, resolve the committed replay or key conflict **before** fresh-admission checks. Other replays still require current authorization and a valid worker generation when applicable.
3. For fresh mutations check resource ownership or grant, current lease and version preconditions, then domain validation and blob attachments. Recheck mutable conditions under the commit lock. A lost connection before receiving a definitive response is ambiguous.

| HTTP | Codes and meaning |
| --- | --- |
| 400 | `invalid_request` for malformed fields or missing headers, `invalid_cursor` for a mismatched continuation |
| 401 | `unauthenticated` for a missing, invalid or expired bearer. Include `WWW-Authenticate: Bearer` |
| 403 | `forbidden` for missing scope, disabled authority or an invalid invitation, including wrong recipient, expiration or revocation |
| 404 | `not_found` for absent or inaccessible private resources, including unknown runs, unpublished versions and foreign blobs |
| 405 | `method_not_allowed` with `Allow` listing supported methods |
| 409 | `key_conflict`, `in_progress`, `share_conflict`, `digest_conflict`, `share_offline`, `queue_full`, `version_changed`, `trial_required`, `worker_bound`, `stale_lease`, `already_granted`, `cancellation_unsupported`, `invalid_transition`, `revision_conflict`, `log_conflict`, `result_final`, `recovery_closed`, `part_conflict`, `parts_missing` or `blob_conflict` for a failed state precondition |
| 410 | `cursor_expired`, `key_expired`, `upload_expired`, `blob_expired` or `run_expired`, each requiring the specific recovery above |
| 413 | `limit_exceeded` for a byte, entry or configured quota bound |
| 415 | `unsupported_media_type` for incorrect content type or encoding |
| 416 | `range_invalid` with `Content-Range: bytes */SIZE` |
| 422 | `validation_failed` for invalid public declarations, parameters or paths, `digest_mismatch` for a failed integrity check |
| 429 | `rate_limited` with integer `Retry-After` seconds |
| 500, 503 | `internal_error` or `unavailable`. A `503` includes integer `Retry-After` seconds |

`retryable` means the identical logical request can be retried after a transient fault, including `in_progress`, `share_offline`, `queue_full`, quota throttling or a transient service failure. Honor `Retry-After` before retrying with exponential backoff and jitter. Refresh expired credentials once. For `stale_lease`, key or digest conflicts and other permanent errors stop the failing operation and reconcile its specific state. Never regenerate a run key automatically.

## Meter exchange

The [recorded example](../verification/meter-run.json) keeps these identities and bytes together. The [meter inputs](../examples/meter-readings/recipient/inputs/readings.csv) have 39 bytes with LF line endings. Assume `/uploads` has verified them for this submitter and version. The IDs are inert examples. Send `POST /api/v2/runs` with `Content-Type: application/json`, a valid bearer and `Idempotency-Key: 550e8400-e29b-41d4-a716-446655440012`.

```json
{
  "share": "sh_92d03b4f20fc4b2396c3b319d255f1b3",
  "version_id": "550e8400-e29b-41d4-a716-446655440001",
  "parameters": {"max_kwh": 120},
  "entries": [{
    "kind": "file",
    "path": "readings.csv",
    "size": 39,
    "sha256": "21d8c2440182161b8094b3584ce7e49ce486858d84d38f088f246bf168e8137e",
    "blob_id": "550e8400-e29b-41d4-a716-446655440002"
  }]
}
```

The service returns `201` with the same receipt on exact replay.

```json
{
  "run_id": "550e8400-e29b-41d4-a716-446655440003",
  "share": "sh_92d03b4f20fc4b2396c3b319d255f1b3",
  "version_id": "550e8400-e29b-41d4-a716-446655440001",
  "state": "queued",
  "accepted_at": "2026-12-11T09:00:05Z"
}
```

Retrieve `GET /api/v2/runs/550e8400-e29b-41d4-a716-446655440003`. The OpenAPI `Run` example gives the matching final observation. Logs close last at `2026-12-11T09:00:10Z`, so `expires_at` is `2027-01-10T09:00:10Z`. Its only output blob has 22 bytes and SHA-256 `58ec5d3472615203c5b7a685782b1471d642bc8001223a61bd4526e5cf8a111f`. Reading `GET /api/v2/blobs/550e8400-e29b-41d4-a716-446655440004` returns the exact [expected CSV](../examples/meter-readings/expected/exceptions.csv). A new request for an offline share instead receives a `409` error such as

```json
{
  "error": {
    "code": "share_offline",
    "message": "The worker lease expired.",
    "retryable": true,
    "request_id": "550e8400-e29b-41d4-a716-446655440030"
  }
}
```
