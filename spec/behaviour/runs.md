# Run lifecycle

Local preparation, server execution, cancellation, reporting and collection have separate state. The user can distinguish an interrupted submission from a job whose worker is unreachable. The [local phases](../interfaces/workspace.md#durable-record) are frozen, prepared and accepted.

## Admission

The CLI [checks availability before preparing fresh inputs](../interfaces/cli.md#submit).
The service makes the admission decision at commit.

1. Authenticate the active account and check the operation scope. Parse a strictly bounded, well-formed request. Identify the logical mutation by account, operation and idempotency key. Compare the canonical original request before applying defaults. Serialize attempts for that key.
2. On matching committed acceptance return the original Receipt before checking mutable access, active version, lease or input expiry. A changed request under the same key conflicts. An expired run returns `run_expired`. Never create another run in either case.
3. For a fresh request recheck private access, exact active version and a live, ready worker lease with `draining: false` and that version in its claimable set. Apply declared defaults, validate the effective object, slots and the caller's verified immutable input references. Lock against access changes, activation, drain, lease closure and cleanup through commit. Reject a stale version, even if its interface is identical. Return `409 share_offline` with no accepted run if the share has no live, ready lease accepting submissions.
4. Apply the current [input byte limit](transfers.md#input-byte-limit) to the
   complete verified inventory, then check the [waiting-run limit](#waiting-run-limit).
   Serialize cap changes and admission. A committed acceptance replay still
   follows step 2.
5. Commit the pin, share display name, [publisher identity](../interfaces/api.md#publisher-on-an-accepted-run), [effective output byte limit](transfers.md#apply-aggregate-output-limits), effective input record, file attachments, queue row and immutable receipt together. A lost response is recovered via step 2. Before commit there is no accepted run and invalid submissions consume no execution capacity.

The accepted identity includes service, share, version, worker and submitter. Claim binds at most one assignment. Execute only from the pinned release. Reusing an idempotency key for `submit --resume` is mandatory. Giving the same data to a new `submit` intentionally produces another run.

## Waiting-run limit

An author can set a limit on accepted runs waiting for a worker claim with
[`share --max-queued`](../interfaces/cli.md#share). Count every accepted run
for that share whose state is `queued` and which has no assignment. The count
spans versions and submitters. A committed claim or pre-assignment
cancellation frees one place. Assignments awaiting launch, including jobs in
an external scheduler's queue, are already claimed.

Serialize the count and insertion with other fresh admissions, claims,
pre-assignment cancellations and limit changes. At or above the configured
limit, return retryable `409 queue_full` before accepting the run or attaching
its inputs. Preserve the prepared upload references under their usual
[expiry rules](retention.md). The same request and key can be retried when
capacity opens. An accepted key still recovers its original receipt.

Continue claiming and processing all previously accepted runs after lowering
the limit. Fresh admissions resume when the waiting count drops below the
new limit. With the limit unset, the usual admission rules apply. Count unassigned runs with an unavailable
pinned release until they are claimed or cancelled.

## Execution

| From | Permitted next state | Evidence |
| --- | --- | --- |
| New receipt | `queued` | Acceptance committed. |
| Unassigned `queued` | Assigned `queued` or `cancelled` | Claim, recipient cancellation and due outage closure serialize under the same run lock. |
| Assigned `queued` | `running`, `unknown` or terminal | Observed start, uncertain launch or authoritative completion, including a fast job. |
| `running` | Assigned `queued`, `unknown` or terminal | The external hook verifies the original job is waiting again, reliable observation is lost, or evidence proves termination. |
| `unknown` | Assigned `queued`, `running` or terminal | Positive evidence for the original assignment. Never automatically enqueue a new launch. |
| `succeeded`, `failed`, `cancelled` | Same terminal state only | Exact replay is safe. A conflicting report fails. |

Assignment and launch are distinct. An assigned external job can wait
for its first start or [return to waiting after it starts](../interfaces/execution.md#requeued-external-jobs).
Keep the original assignment and its occupied job slot in either case.
The [waiting-run limit](#waiting-run-limit) counts work without an
assignment. Loss of lease makes the nonterminal state of assigned work
unknown until fresh evidence arrives. Unassigned runs keep their pins
through the [worker outage window](retention.md#unclaimed-runs-during-worker-outages).
A transport failure at the recipient marks the local observation stale
without modifying the server.

Record `accepted_at` on admission, `started_at` when the original program
start is known, and `finished_at` on confirmed termination. Preserve an unknown start as null, including pre-start cancellation. Keep actual service, supervisor or scheduler times when established. For state-only hooks leave an unproven start null and persist the first authoritative terminal observation time as `finished_at` when the true finish is unavailable. Reuse that timestamp on retry. Clock differences do not authorize a state transition. The service orders worker reports by assignment revision. Replays preserve that revision and confirmed terminal outcomes.

### Execution budget

A published version can declare `execution_budget_seconds` for cancellable
runs. Use the accepted run's pinned version. The service records one UTC
deadline when the first confirmed `running` observation commits. Use
the trusted actual start time plus the configured duration. For state-only
evidence use the service commit time of that first running observation
as the basis and leave `started_at` null. Time queued before execution
does not consume the budget. A run that terminates before any confirmed
running observation can finish with the deadline unset.

Use the saved deadline on recovery. Time continues to elapse once it is
set, including while a started job is queued again, during uncertainty,
or during a worker outage. A lease change, a later running observation
or later start evidence preserves the deadline. The live worker
checks it while supervising the original assignment, even when execution
state is unchanged. For an open assignment whose deadline passed during
an outage, resume supervision under the live lease and report the
[budget expiry](../interfaces/api.md#record-a-budget-expiry) when due. When the service confirms the resulting durable
request, the worker delivers it through the ordinary cancellation path.
Apply the usual checks for a verified live execution, and coalesce an
already pending recipient request with the budget request.

A cancellation acknowledgement leaves the job slot occupied. Record the
actual evidenced outcome and release the slot under the normal
[parallel job rules](workers.md#parallel-job-limit). Confirmed cancellation
can produce a partial result. Completion that wins the race keeps its
observed outcome. A smoke trial uses its own recorded deadline.

## Observation order

The service initializes `observation_revision` to zero when accepting a
run. Advance it by one in the same transaction whenever another field in
the public `Run` changes. One commit advances it once, even when it changes
execution, cancellation, delivery and expiry together. A revision identifies
one complete `Run` value for that run ID.

Reads, exact replays and writes that leave the public fields identical
preserve the current revision. Log data advances the log offset. Log
closure, result finalization and changes to [recovery and expiry](retention.md#automatic-recovery-closure)
affect the `Run`.
Worker execution reports continue to use their assignment's revision.

Record lease-induced changes to `unknown` with their revision before
exposing an observation of the affected run. Order this change with recovery
evidence and terminal reports. Never reuse or wrap a revision. An increment
outside the wire range fails atomically with a service integrity error.

## Cancellation

* Before assignment, recipient cancellation or [due outage closure](retention.md#unclaimed-runs-during-worker-outages) atomically prevents any claim, records `confirmed` and `cancelled`, closes empty logs and finalizes `{"complete":false,"entries":[]}`. Use the service commit time for the finish. No worker contact is required.
* After assignment a supported request commits `requested` before attempting delivery. The worker reads it even after reconnect. If the worker proves launch has yet to occur, it suppresses launch and confirms cancellation. Otherwise use the [supervisor or external hook](../interfaces/execution.md). A delivery acknowledgement leaves the request pending.
* An assigned external job without cancellation support exposes `unsupported` and rejects the action. Repeating a pending request is safe. Deliver only to the same verified live target, including an external job that is pending again. Unknown cannot be treated as stopped.
* Confirmed cancellation yields `confirmed`. Success or failure winning a pending request yields `superseded`. Absent a request the disposition is `none` unless unsupported or an external cancellation is observed. Repeating a terminal cancellation returns the actual outcome. Waiting can therefore report success.

## Delivery

Execution can finish before logs or the inventory. `logs_closed` refers to both streams. `result: null` means pending while delivery can still recover. A finalized Result is immutable and may have zero entries. Wait for execution only in watched status and waiting cancellation. Follow logs through closure. Collect once both termination and final inventory exist, independently of log closure. When [recovery closes](retention.md#automatic-recovery-closure), report the last evidenced outcome and allow collecting any retained finalized result. A closed run with no final inventory has no collectable result.

[Completeness rules](../interfaces/inputs-outputs.md#inventory-and-finalization) permit a successful program with missing outputs and a failed run with verified partial files. Collecting all available bytes sets local `collection: "verified"` in both cases. It cannot change the run outcome or the service's `complete` flag.
