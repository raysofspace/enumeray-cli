# Acceptance criteria

These cases specify required product behaviour. Record pass, fail or blocked for **each** ID from the [catalogue](../FEATURES.md), with client and service commits, environment, case inputs, request and run IDs, redacted observations, actual file hashes and a link to the test or evidence. Never record invitation secrets or bearer tokens. A failed invariant fails the case even if a later retry succeeds.

## Test environment

Use disposable PostgreSQL and S3-compatible storage, an identity issuer with distinct verified owner, recipient and unrelated accounts, separate home directories and a controllable network proxy. No execution-host ingress. Exercise normal compiled binaries and HTTP routes. A service-only harness may synchronize at commit boundaries and capture counters. Use controlled clocks for expiry, bounded fault injection and deterministic barriers for races. Run each competing commit order. Count database rows, launch intents, actual starts and scheduler allocations independently.

## Canonical meter journey

1. Use fresh copies of the [meter project and recipient workspace](../examples/README.md#meter-readings-and-defaults). Deny recipient access before redemption. As owner run `enumeray share . --with colleague@example.org`. Require a private file, successful staged trial and visible reference. The unrelated account cannot redeem the file.
2. As recipient run `enumeray submit SHARE --invite-file PATH --wait` with the supplied `max_kwh` of 120. Require the human notice identifying the publisher and where the inputs go before the first upload request. Expect exit 0, one accepted run, one execution, a complete result, verified local collection and no undeclared outputs.
3. Compare the entire CSV, including final LF, to [exceptions.csv](../examples/meter-readings/expected/exceptions.csv). The only data row is `M-02,143`. Validate [run.json](../interfaces/schemas/run.schema.json) and compare the semantic fields with the [reference record](meter-run.json), substituting runtime IDs and times. Recompute file sizes and hashes independently.
4. Repeat with an empty parameter object and require both M-02 and M-03. Repeat with the original snapshot after an acceptance fault and verify the original input bytes and single run. Revoke the grant, confirm fresh denial and collect an existing run. Stop the worker and test offline admission separately as the owner.

### First run from raw readings

1. Share the canonical meter project with an invited recipient. Give the
   recipient a clean workspace, the share reference, the private invitation
   file and three raw readings. M-01 recorded 82 kWh, M-02 recorded 143 kWh and
   M-03 recorded 110 kWh.
2. As the recipient, redeem with `enumeray access accept --invite-file PATH`,
   inspect with `enumeray describe SHARE` and scaffold with `enumeray init SHARE`.
   Confirm that the description gives the input file name, CSV header, units
   and report semantics. Require `init` to show that description with line
   breaks intact, including the two-reading CSV, submit command and expected
   report. Verify that `inputs/readings.csv` is an empty template. Use the
   guidance and raw readings to fill it with all three readings in order.
3. Run `enumeray submit --set max_kwh=120 --wait`. Require one new run with
   `state: "succeeded"`, `result.complete: true` and `collection: "verified"`.
   Check the frozen input CSV contains all three readings in order. Compare
   `outputs/exceptions.csv` byte for byte with the [reference report](../examples/meter-readings/expected/exceptions.csv).
   Require the header `meter_id,kwh` and only the data row `M-02,143`, each
   terminated by LF.

## Two-share handoff

1. Publish the meter and digest examples with distinct verified owner accounts.
   Redeem both invitations as one recipient and run the
   [documented handoff](../examples/README.md#chain-a-meter-report-into-a-second-share)
   from separate disposable recipient workspaces. Require exit 0 and exactly
   one acceptance and launch for each share.
2. Compare the collected meter report with the
   [reference CSV](../examples/meter-readings/expected/exceptions.csv).
   Require the digest run's frozen `inputs/payload.txt` to match those bytes,
   including the final LF. Require the digest worker's `digest.txt` to match
   an independently computed SHA-256 over those bytes, followed by LF.
   Observe the digest publisher notice before the second share's first upload.
3. Append the invalid reading specified in the example and repeat in the
   same workspaces. Require the meter run to fail after producing the partial
   CSV. Check the script's exit 1, the reported `success_required` error and
   the same CSV bytes in the failed run's collected outputs. Check that the
   second share has no new input reservation, accepted run or launch and
   that no new local digest run exists.

## Out-of-order run observations

1. Submit a long-running job with the first claim held. Require revision
   zero before releasing the claim. Once running, let the service read observation N for
   one CLI `status RUN` and hold the reply. Expire the worker lease while
   the program continues running. A second status invocation in the same
   workspace must see and save `unknown` at N + 1, even if background
   expiry cleanup is pending. Deliver the held reply. The first invocation
   reports the saved `unknown` and preserves N + 1 in the run record.
2. Recover the same assignment under a live lease. Report fresh evidence
   of `running` and require N + 2 with the same start time and one launch.
   Deliver a delayed N + 1 observation after saving N + 2. Require
   `status --watch` to report the recovery without repeating an older
   observation.
3. Test terminal confirmation, result finalization and log closure as
   separate commits. Require one revision increment for each and require
   the expiry in the revision of the last commit. An ordinary log append
   outside recovery and an identical report replay preserve the public revision.
   Hold a
   pending `status RUN --outputs` reply until `collect` saves a verified
   collection. Require the late status to report the saved finalized
   inventory and preserve the verified collection. Separately cancel
   before assignment and require one revision increment for its atomic
   state, log and result changes.
4. Inject a valid-shaped reply with the same revision and different
   content. Require exit 1 with `revision_conflict` and preserved record
   and files. Repeat with a higher revision that changes a finalized
   result, the publisher or the output cap recorded at acceptance. An identical
   observation at the saved revision is safe to replay.

## Recover from a worker-state backup

1. Hold an accepted assignment just before its launch intent is written.
   Snapshot the private state with the original binding, journal and release.
   Release the launch barrier and count one real start independently of the
   snapshot. Fence the sharing worker and keep the original supervisor and
   execution workspace available independently of the snapshot.
2. Restore the readable snapshot using the operator procedure. Withhold
   the independent execution evidence during reconciliation. Require
   `unknown` under the original assignment and release, and an owner
   diagnostic naming the affected run. Restart again with the same evidence
   gap. Require the total launch count to remain one. With a one-slot
   worker, require a second accepted run to remain unassigned while the
   original execution is unresolved.
3. Reveal the independently verified record for the running execution.
   Require reattachment to that execution and normal delivery of its
   terminal outcome, logs and verified files. Check one assignment and
   one launch overall.
4. Repeat with a separate run and independent evidence covering the interval
   from its claim through fencing and establishing that the program never
   started. Require a single first launch under the original assignment.
   Check that the proof is evaluated before the launch decision.

## External execution journey

Use a bounded job in a real environment chosen by the author. Run the
author's launcher and hooks through the paired CLI and service with separate
signed-in accounts. Record the backend, its prerequisites, the hooks in use
and the original execution identity.

1. Accept a job, lose the backend's submission reply and restart the worker
   with the same state. Use the original intent to recover the matching job.
   Count one backend submission and one execution. If identity cannot be
   established, observe `unknown` and preserve the original intent.
2. Collect the result with `submit --resume RUN --wait --require-success` and
   compare every expected byte. Repeat with a job that produces a partial
   result before a confirmed failure. Verify the retained bytes and exit 1.
3. Exercise cancellation before termination and after completion if the
   workflow supplies `cancel`. Confirm that only the original job is targeted
   and that the observed outcome wins. With no cancellation hook, exercise
   an unsupported request after assignment. If the workflow supplies `fetch`, interrupt it and
   verify recovery in the original workspace. Exercise result download retry
   in either configuration. Clean up only identified test work.

The chosen setup must exercise the behaviours included in the qualification
claim. Retain the deterministic [EX-04](#ex-04) cases alongside this real
execution evidence. A claim about a specific backend requires its own
evidence from that backend.

## Bounded Slurm journey

This is one example of a real external execution test. Use it for a
Slurm-specific qualification claim. Run the [wrapper](../examples/README.md#slurm-submission-host) through the same two-account commands on an approved disposable cluster with accounting, a shared directory and the sample's three-minute job limit. Use `--wait --require-success` for submission. Record the original launch intent, allocation, cluster, UID and final evidence. Require exit 0 and exactly `3` and LF in the verified `count.txt`. Repeat after accepting the job but dropping the submission reply and restarting the sharing process. Assert one scheduler submission, one matching allocation and a recovered handle.

Hold a bounded job at a barrier. Deliver cancellation once before releasing the job and once after a separately confirmed completion. Verify the matched allocation in each case, one actual cancellation in the first case, no signal to another job and the true terminal outcome in both. Simulate ambiguous accounting separately and require unknown with zero new submissions. Clean up only the identified fixture jobs.

For a separate run, share a disposable variant whose batch script writes
`count.txt` and then exits nonzero. Submit with `--wait --require-success`.
Require the original allocation's confirmed failure, an incomplete result,
verified collection of `count.txt` and CLI exit 1. Compare the collected file
with the same expected count.

## Feature cases

### Identity and sharing

#### ID-01

**[Authenticate a user](../interfaces/configuration.md)**

Start with two eligible issuer subjects and no service accounts. An unknown
account's `GET /me` cannot create it. Lose the first `PUT /me` reply and
repeat, including a concurrent first sign-in for the same subject. Require
one account UUID, one creation and a read-only `GET /me` returning that
account. The second subject creates a distinct account and redeems an invitation
after sign-in. Exercise the normal account endpoint in M1 with the disposable
issuer and the full device flow in M2.

Refresh an access token during a transfer. Interrupt after saving the rotated
pair but before account synchronization. Resume with that pair, confirm the
original account and preserve the request key. Check that the issuer detects
reuse of a replaced refresh token. Logout clears local access. Reject an
unverified email, an ID token, a worker token, a wrong audience or an invitation
pointing to another origin without an account or resource mutation.

Change the first subject's verified email and synchronize it with a newer
access token. Require the same UUID, ownership, grants and accepted runs.
Try an old token carrying the previous email and a fresh token for another
subject claiming the same normalized email. Neither can change the account or
obtain its access. Disable the first account and retry sign-in with an otherwise
valid new token. Require denial and preserve the disabled binding.

#### SH-01

**[Reserve and resume a private share](../behaviour/sharing.md)**

Start the same project twice, in sequence, then rename it. All observations give one reference. Another owner using identical source gets an independent reference. A concurrent start cannot displace the healthy worker.

With a disposable project and a run accepted before launch, withhold the
active staged release and restart with the same binding and worker state.
Require the previous version to report offline and an owner diagnostic
naming the unavailable release. The accepted run retains its pin and never
launches from the working copy. Restore the exact release and verify the
same share and version become ready. Repeat with an unavailable pinned
Python interpreter, then restore the recorded runtime.

#### SH-02

**[Stage an immutable version](../interfaces/publication.md)**

Place an unrelated secret, a nested declared file and a fixture beside the entrypoint. Inspect the staged tree and captured public request. Only selected bytes appear on the host. The request contains only the public projection and digest. Change a declared byte and observe a new version.

#### SH-03

**[Check a candidate before activation](../interfaces/publication.md#smoke-trial)**

Change one expected LF to CRLF, then separately add an extra output and exceed the trial deadline. All three block activation. The prior version and display name still serve. Interrupt after launch and prove the same trial identity, deadline and launch count on restart.

With `--max-parallel 1`, restart with a live assignment and a new candidate
requiring a trial. Confirm that the trial waits without starting its deadline.
After the assignment reaches a confirmed terminal state, observe one trial
launch. Lose the session while that trial may still be running and verify that
the replacement worker keeps its slot occupied until it has definitive evidence.

Use a controlled clock and a trial whose comparison would finish 240
seconds after the recorded start. With no override, require timeout after
120 seconds.
Set `smoke_test_timeout_seconds` to 300 and require the exact matching
result to pass before the deadline. The changed declaration yields a
different candidate digest. Keep all worker slots occupied before launch
and verify the budget begins only after the trial gets its slot and starts.

Interrupt the configured trial after launch and edit the timeout in the
author's project. Resume the original trial under its saved identity,
digest and deadline. At its recorded deadline, require timeout with the
prior publication still serving. A late matching result cannot activate
the candidate. Reject an invalid timeout or a timeout supplied without a
fixture before registering or launching that candidate.

#### SH-04

**[Activate conditionally and pin work](../behaviour/sharing.md#activation-and-availability)**

Publish a release, then edit its entrypoint in the project to produce distinct
output bytes with the same input and output slots. Stop the worker and restart
from the same project. Verify admission is closed after lease release and
through recovery. With two job slots, pause the candidate trial. Require
the same share reference and a `ready` event for the original version.
Accept and finish a run using the original staged bytes while the trial is
still paused. Complete the trial and activate the candidate. Verify a new
`ready` event and a later run using the edited bytes and new version ID.

Pause one accepted run before claim and one after launch. Record the first
version ID from `describe`. In a recipient workspace with valid file inputs,
start a fresh submission requiring that version. Pause it after the input
uploads verify and before admission. Activate a changed release with the same
input contract and race a stale activation. The stale activation conflicts.
Both accepted runs use the first digest. Release the paused submission and
require `409 version_changed` with no accepted run for that request.

From the same workspace, try a fresh submission expecting the first version
again. Verify exit 1, both version IDs in the diagnostic and zero new uploads
or runs. Run again with the newly active version's ID and the existing inputs.
Require acceptance pinned to the new version.

On a new share, read the null active version and sequence 0 from
`ReservedShare`, then activate A using the initial pair. Under the same live
lease, prepare an activation of C with expectations A and sequence 1. Hold
it before the activation transaction. Activate B at sequence 2 and
reactivate A at sequence 3. Drop the rollback reply and recover its original
response by exact key replay. Check through `ReservedShare` that the counter
is still 3. Release the request for C. Require `409 version_changed` with
`retryable: false`, and verify that A, its display name and sequence 3 are
unchanged.

Prepare two display-name overrides for A from sequence 3. Commit one and
require sequence 4. Submit the other with its original expectation, observe
the same conflict and verify that the committed name survives. At the maximum
wire sequence, require a fresh activation to fail with `409 invalid_transition`
and preserve the committed publication.

Race a valid fresh activation against drain on the same live lease. When
activation wins, require one counter increment and an exact keyed replay
that returns the committed response while the lease drains. The current
description reports `online: false`. When drain wins, require retryable
`409 share_offline` with the pointer, name and sequence unchanged.

Exercise [replacement of an unavailable active release](#replace-an-unavailable-active-release)
and [staged-release reclamation](#reclaim-staged-releases) on the paired
service and worker.

### Replace an unavailable active release

1. Publish A, accept unassigned runs pinned to it and make its staged release
   or runtime unavailable. Restart the bound worker. With the new lease
   unready and admission closed, stage B and hold its required trial. Require
   A to remain active and offline, with its queued runs still pinned and
   their recovery deadlines recorded. Fail the trial in a separate attempt,
   and verify the active pointer, sequence and unready lease are preserved.
2. Pass B's trial and activate it with `open_admission: true`. Race fresh
   admission against the activation commit in both orders. Require A to stay
   offline up to the commit. After the commit, the same share takes fresh
   submissions for B with `ready: true` and only B in `ready_versions`.
   Drop the activation reply, run a heartbeat and replay the key. Require
   one activation sequence increment and a claimable B. Exercise stale
   activation expectations and a fenced lease. Require neither to publish
   a candidate or change readiness.
3. Claim B work while the older unassigned A runs retain their queue
   positions and deadlines. Reverify A and report it before the deadline.
   Require the oldest eligible A run to execute from the original A
   release while B stays current. In a separate outage, restore A at or
   after the deadline and require the cancelled run to stay unassigned.
   Confirm the same acceptance receipt with no second launch.
4. Leave only unavailable A runs in a ready draining lease's queue.
   Require a retryable refusal instead of an empty-queue confirmation.
   After the remaining runs recover or close, require the normal drain
   completion checks to pass. Publish a verified older version in a
   readiness update, then renew with readiness omitted and verify the set
   is preserved. Reject an unknown, foreign or unpublished version in a
   readiness update.

### Reclaim staged releases

1. Publish A, accept a run without claiming it and activate B. Check
   that A stays staged even with an empty assignment list, and that B
   stays staged as the active version. Claim A's run and finish execution
   while holding result or log completion. Require the service to keep
   protecting A. After delivery settles, wait for the worker to reclaim
   A's staged tree. Compare the author source with the fixture, read A's
   published contract through the API and collect the exact finalized result.
2. Close recovery for an unknown execution pinned to a superseded
   release. Require the service check to allow reclamation, then withhold
   local proof that the execution and its hooks have stopped using that
   release. Require the worker to keep it. With a different share's
   bound worker, require `404 not_found`. With a lost lease, require
   `409 stale_lease` and discard any delayed positive response.
3. Race reclamation and reactivation in both orders. When activation
   wins, keep the staged release. When detachment wins, restage the
   identical digest before activation, then verify a fresh run uses the
   original version and bytes. Repeat with unavailable original bytes
   and require a diagnostic with the current version still serving.
   With an unresolved activation reply, keep the release until the
   activation has been reconciled. After a failed service check, keep the
   release until a new authorized check succeeds.
4. Interrupt deletion after detachment, stage the same digest again and
   resume maintenance. Require the new canonical directory to remain
   usable and the detached directory to be reclaimed.

#### AC-01

**[Invite a verified recipient](../behaviour/access.md)**

Inspect both invitation entry points. File permissions are 0600. A wrong user, swapped share, altered token and expired copy create no grant. A lost successful redemption reply recovers the same account. Search argv, logs, CLI JSON and export for the actual token and find zero matches.

#### AC-02

**[List, rotate and revoke access](../behaviour/access.md#revocation-boundary)**

Page through grants, rotate an unconsumed file and revoke a granted account. Old invitations fail. Race revoke against acceptance in both commit orders. Only a previously accepted run remains observable and retrievable by its submitter.

#### AC-03

**[Enforce object-level privacy](../interfaces/api.md#principals-and-scopes)**

Use distinct verified emails and account UUIDs for the publisher and recipient.
After the recipient redeems, require `Description.publisher` to match the
publisher's account. Require the same private `404 not_found` before redemption,
after revocation and for an unrelated user. Neither publisher value appears
in the denial. Try a private description, run detail, run log, result blob
and upload part as an unrelated user and as a worker for a different share. Try a worker claim
as an unrelated user. All are denied without exposing names, sizes or owner
details. A grant alone confers no access to another recipient's output.

Before a queued run is assigned, use its share's worker with a live lease to
try to inspect the assignment and read an input blob. Require denial. After
claim, use a different worker with its own live lease to try to inspect the
assignment, read its input or reserve an output upload for it. Require denial
without an upload reservation or disclosure of run data. With a ready lease
and an empty queue for the calling worker, require `204` from claim even when
another share has queued work. Verify the other share's queue is unchanged.

#### AC-04

**[List accessible shares](../interfaces/cli.md#shares)**

Sign in with a published share of your own, published shares granted by
other authors, an unredeemed invitation and an unpublished reservation.
Include two published shares with the same name and different publishers.
Stop one granted share's worker. From an empty directory on the same
service, require `shares` to show exactly the owned and granted published
shares, with their full references, names, publisher emails and availability.
Verify the display order, the single JSON result and zero workspace writes.
Use the offline share's listed reference to read its published description.
A signed-in outsider sees an empty result and exits 0. Deny a worker token.

Use one-reference pages from a snapshot with at least three eligible shares.
After the first page, revoke access to the second share and redeem a new
grant. Rename the third share and close its admission before its page is
read. Require the second page to be empty with a continuation and the third
page to show the current name and offline status. Reject use of that cursor
by another account. A fresh list includes the newly granted share and omits
the revoked share. A description request using the revoked reference from
an earlier listing gets the usual private-resource denial.

### Recipient and workspace

#### CL-01

**[Inspect and initialize](../interfaces/cli.md#init)**

Use the [first run from raw readings](#first-run-from-raw-readings) to verify that `init` displays the published worked example alongside the templates and creates an empty input file. Describe the offline meter version after access is granted. Check the publisher's verified email in human output and both publisher fields in JSON. Initialize twice over a user-edited file. Preserve existing bytes and defaults, identify missing values, leave optional slots absent and create zero runs. A conflicting binding fails before any write.

#### CL-02

**[Select a workspace and resolve aliases](../interfaces/workspace.md#identity)**

Use `-C ./case` from the parent and compare with the absolute `-C` path.
Require other relative arguments to resolve from `case` in both cases.
Reject relative `ENUMERAY_CONFIG` and `ENUMERAY_SHARE_PYTHON` overrides when
the respective setting is used. Freeze two runs within one millisecond and
race two equal aliases with different case. Exactly one claimant wins the
alias. List in directory order, remove the disposable index and rebuild it.
Omitted single-run targets with zero or several runs return 2.

#### CL-03

**[Apply effective parameters](../interfaces/inputs-outputs.md#effective-values)**

Omit the threshold, then override it twice, ending at 120. Verify canonical values 100 and 120 respectively. Unknown keys, duplicate JSON names, a negative threshold and a quoted number fail locally before upload. Direct invalid submissions also fail at the service.

#### CL-04

**[Submit and collect in one command](../interfaces/cli.md#submit)**

Execute the [canonical meter journey](#canonical-meter-journey) with no `init`. Observe the publisher notice before any upload, including when `submit` redeems the invitation. Compare the exact receipt, snapshot and output bytes. Repeat without SHARE using `--wait --require-success`. Require exit 0 and a different ID and key. With a saved default, an explicit alternate share changes only its own run. In a separate empty workspace, complete the [first run from raw readings](#first-run-from-raw-readings) using the published instructions.

From a workspace with valid inputs, submit with `--expect-version` and a
well-formed UUID that differs from the active version ID. Require exit 1 and
`version_changed` with both IDs in the diagnostic. In JSON, require
`retryable: false`. Check that the mismatch creates zero local runs, uploads
or accepted runs. Repeat with the ID from `describe` and require that version
in the receipt. An invalid UUID or use of `--expect-version` with `--resume`
exits 2 before network mutation.

With an authorized description reporting `online: false`, run fresh `submit`
and `--json submit --wait` against valid file inputs. Verify exit 1 immediately
after the description and a message that the share is closed to new runs. In
JSON, check `share_offline` and `retryable: true`. Observe zero input reads,
workspace writes, uploads and submission requests. A version mismatch on the
same closed share still reports `version_changed`.

Repeat with `online: true`. Pause the fresh submission after file upload,
close admission and let the request reach the admission check. Require a
service `409 share_offline`, zero accepted runs and the prepared local record
intact. Edit the working inputs, reopen admission on the same version and
resume by local ID. Require one accepted run with the original frozen inputs
and request key.

Run `enumeray --json submit --wait --wait-timeout 1s` with a controlled
monotonic clock. Delay the acceptance reply longer than one second. After the receipt
is saved, keep the run queued and hold the first status response. Require one
second of collection budget after saving the receipt, then exit 3 and one
`pending` record with the original receipt, local ID, path, null observation
and absent collection. Observe no cancellation. Resume with both wait options.
Allow the run to finish and collect within its new budget. Require exit 0 with
the same receipt, with one acceptance and launch across the invocations.

#### CL-05

**[Report status and structured output](../interfaces/cli.md#automation)**

Parse every finite invocation as exactly one JSON object and live output one event at a time, including non-UTF-8 logs. Exercise exits 0, 1, 2, 3 and 130. Watch a failed program to terminal state. The status command succeeds and the run reports failure. Supplying `--require-success` without `--wait` exits 2 before mutation for fresh and resumed submissions.

For both fresh and resumed submissions, reject `--wait-timeout` without
`--wait`, and reject `0s`, `10`, `1.5m` and `4294967296s` as timeout values.
Require exit 2 before mutation.

Inspect a single accepted run with `status RUN --outputs` before and after
result finalization. Require a pending indication before finalization. For a
finalized incomplete result, compare every retained entry's path, kind and file
size in manifest order, including a zero-byte file and an empty directory.
Require the incomplete indication. Verify that a finalized empty result is
reported as empty. Check that the listing reports an unset deadline when
`expires_at` is null, and shows the service's exact UTC deadline once set.
In JSON, compare the selected run's `observation.result` and
`observation.expires_at` with the service observation. Observe zero blob requests and zero files created
in the output directory during inspection. Require exit 2 if `--watch` and
`--outputs` are combined.

Exercise [out-of-order run observations](#out-of-order-run-observations)
with concurrent status and watch requests against the same workspace.

#### CL-06

**[Resume an ambiguous submission](../behaviour/recovery.md)**

Drop the acceptance response after commit, edit and remove the editable inputs,
revoke the grant and close the lease. Resume with `--wait` using the local ID.
Verify the exact acceptance request and key are replayed before any
availability check. Recover the same receipt without a second run. Damaging
a pending frozen byte blocks upload.

#### CL-07

**[Validate inputs before submitting](../interfaces/cli.md#validate-inputs-before-submitting)**

With an authorized meter description reporting `online: false`, check a
recipient directory with no saved binding and `max_kwh` set to `120` in
its input file. Run
`enumeray --json submit SHARE --validate-only --set max_kwh=-1 --set max_kwh=120`.
Require exit 0 and one result with the share, checked version ID and
`online: false`. Require `parameters: {"max_kwh":120}` and
`parameter_sources: {"max_kwh":"set"}`, even though the file contains the
same value. Check the human report labels that value `--set`.
Compare the workspace before and after and verify that no run, default
binding, snapshot, upload reservation or submission is created.

Initialize a meter workspace on a version whose default is `100` and
fill its required input file. Publish a second version with a default of
`150` and stop its worker.
Validate the original workspace on the new version without `--set`.
Require the new version ID and the effective value `100` with source
`"file"`. Check that the human report names `parameters.json`. Use a
separate input root with a valid meter file and an empty parameter object
via `--inputs`. Require `150` with source `"default"` and the human label
`published default`. Reopen the share and submit those same inputs with
`--expect-version` set to the checked version. Compare the saved effective
parameter object with the preview. Require empty `parameters`
and `parameter_sources` on a successful check of a program with no
parameters.

Repeat separately with a missing `readings.csv`, an invalid parameter and a
link in place of the regular input file. Require exit 2 and the path or parameter.
Supply a different expected version and require exit 1 with `version_changed`
before input traversal. Combining validation mode with `--wait` or
`--invite-file` exits 2 before network mutation.

After a successful check, remove a required input and reopen the same version
for submission. A fresh submit rechecks the input and fails before uploading
or accepting a run. With a described input byte limit, repeat the read-only
check with an inventory one byte over it. Require exit 2 and
`limit_exceeded` with no workspace changes or upload reservations.

#### CL-08

**[Recover a result from another machine](../interfaces/cli.md#collect-by-service-run-id)**

Submit to two shares as one recipient using separate workspaces. Include a
pending run and a finalized run. Use a multiline description and a default
threshold of 100 for the finalized run's publication. Submit with a threshold
of 120, a known input file and an empty input directory. Produce a multi-range
file at `reports/summary.csv` and a different file at `summary.csv`. After
acceptance, edit the original input file. After finalization, have the
publisher activate a new version with a different description and a default
threshold of 150. Change the publisher's verified email under the same account
and rename the share. Check that `describe` shows the new description, default
and email. Revoke the grant and stop the worker.
Collect the finalized run from its original workspace with an export.
Require the accepted publisher ID and email and the original description,
including line breaks, in both `run.json` records. Sign in as the original
submitter from a new home and empty directory. Require `runs`
to show the original share names, timestamps, state and result availability
across workspaces. Verify the list reads metadata only. Check that the CLI
reports the service ID needed by recovery even though the original workspace
is absent.

Use one-item pages and hold the listing across a new acceptance and an
expiry. Require stable newest-first order, including for two equal acceptance
times. Skip expired entries on continuation and show the newer run only on a
fresh listing. Require denial when a different account, including the share
owner, tries to list, inspect or collect the recipient's runs. Reject a cursor
transferred to that account.

Use each listed service UUID with `status --run-id RUN_ID --outputs` from
the new directory. Require the pending report for the unfinished result.
Compare finalized paths, kinds, file sizes, completeness and the deadline
with the service observation. Require one JSON result with the service
`run_id` and `observation`. Verify zero blob reads and no workspace or
output files created. Require zero accepted-input metadata requests during
listing and inspection. A malformed UUID, missing `--outputs`, local run
selector or `--watch` with `--run-id` exits 2 before service requests.

Use `collect --run-id RUN_ID --output DIR --file reports/summary.csv` for
the finalized run. Interrupt after a verified range checkpoint and resume
with a new invocation. Verify both invocations request only the selected
blob, with only missing ranges requested on resume. Check that the installed
bytes match and that other outputs and `result.json` are absent. Require
zero accepted-input metadata requests and exit 0 with `collection: "partial"`
and the absolute `file_path`. Select a missing path, a directory and an unsafe
path in separate invocations. Require exit 2 before blob reads or output
writes. Try a conflicting destination and preserve its contents.

Run `collect --run-id RUN_ID --output DIR` on the same destination. Inject
an input metadata reply for a different run. Require exit 1 before blob
requests or output writes. Preserve the matching selected file and resume
with the correct metadata for the original submitter after revocation.
Reverify the selected file with zero further blob reads for it, collect the
remaining entries and install the matching [result
record](../interfaces/workspace.md#recovered-results) last. Require
`collection: "verified"`, the accepted publisher ID, original email and
exact original description in `result.json`. Check the saved threshold is
120 and the input inventory matches the accepted file's relative path,
size, SHA-256 and the empty directory. Require zero input blob requests.
Require the original email in human collection output and confirm one
admission and launch overall.

Edit the saved threshold in a separate copy of the recovered result.
Require a file conflict on full collection and preserve the destination.

Send the input metadata request under a different user, including the share
owner, and require `404 not_found`. Require denial with an assigned worker
credential as well. Collect a pending run without waiting and require exit 3
before creating output paths. Require `410 run_expired` for the submitter's
inspection, input metadata read and collection at expiry. Preserve existing
local files.

### Logs and cancellation from another machine

Use a separate cancellable run that emits distinguishable stdout and stderr
records. Revoke the grant after acceptance while the run is still active.
From an empty directory in a new home, sign in as the submitter and obtain
the service UUID from `runs`. Read `logs --run-id RUN_ID --stream stderr`.
Require the retained stderr bytes through the initial snapshot boundary.
In JSON mode, follow both streams with `logs --run-id RUN_ID --follow`.
Disconnect after a page is consumed, resume from its cursor and require
each retained offset once in service order.

With both streams redirected and no controlling terminal, induce a missing
history error after stdout and stderr log bytes have been emitted in human
`--stream all` mode. Require exact log bytes on both streams and a nonzero
exit status. Repeat with `--follow --json` and require the error and recovery
instructions with the service UUID. Before any log bytes have been emitted,
require a human error on stderr when no controlling terminal is available.

Hold terminal confirmation and drop a committed cancellation reply for
`cancel --run-id RUN_ID`. Require its retry to report the same run and
`requested` disposition. Repeat with `--wait`. Confirm termination while
holding log closure. Require one JSON result with `run_id`,
the actual terminal observation and exit 0. Then close the logs and require
the follower to drain the retained history before exiting. In a separate
race, let the program finish normally while cancellation is pending. Require
`cancel --run-id RUN_ID --wait` to report `succeeded` and `superseded`.

Try both commands under another account, including the share owner.
Require `404 not_found` before any log bytes or cancellation mutation.
At expiry require `410 run_expired` for the submitter. For each command
try a malformed UUID and a valid UUID combined with a local run selector.
Require exit 2 before service requests. Throughout, verify that the new
directory has no run records or output files created by these commands.

### Execution and recovery

#### WK-01

**[Admit through an outbound lease](../behaviour/workers.md)**

Deny inbound host traffic. Observe outbound HTTPS only. Before the share
accepts any run, obtain the bound worker credential as its owner. Acquire an
unready lease, reconcile an empty assignment list and become ready. An empty
claim returns `204`. Submit successfully while ready and claim the run using
the same credential and live lease.

Send a valid fresh submission directly to the service after explicit lease
release and, separately, after abrupt loss plus 60 seconds. Both requests
return `409 share_offline` without acceptance.
A delayed write from the old generation cannot mutate its successor.

#### WK-02

**[Recover an assignment](../behaviour/workers.md#session-protocol)**

Lose the first claim reply before journaling the assignment. With an intact ledger, recover and launch once. Repeat with a lost ledger after possible launch. Observe unknown and no new launch. Include a terminal assignment with unreported results on a later page.

With `--max-parallel 1`, leave one live assignment and one unassigned queued
run. Restart without the flag and return the live assignment on a later page
during recovery. Observe the saved limit and no further claim while the first
assignment may still be running. Confirm its termination and check that the
queued run can be claimed while result delivery is pending.

Run the [worker-state backup case](#recover-from-a-worker-state-backup) with an
older readable journal and independently held execution evidence.
Exercise [empty-claim reclamation](#reclaim-empty-claim-records) in the
paired service.

### Reclaim empty claim records

1. Under a ready lease on an empty queue, commit an empty claim and drop
   its `204` reply. Admit a run and retry the original key on that lease.
   Require the same `204` and zero assignments. Claim with a fresh key
   and require one assignment and a recoverable `200` reply.
2. Run the reclamation sweep while the lease is live and require both
   records to remain. Exercise explicit release and expiry without a
   successor. After either closure, run maintenance twice. Require removal
   of the empty claim record. Check that the assignment, its `200` claim
   record, the accepted submission key and the closed lease identity
   remain.
3. Admit work under a ready successor lease and resend the saved empty
   claim with its original lease and key. Require `409 stale_lease` and
   no assignment. Require rejection of an attempt to reacquire the old
   lease ID. Recover the earlier assignment under the successor.
   A fresh successor poll can claim the new run.
4. Control the final decision of an empty long poll against lease closure
   in both orders. A committed `204` becomes reclaimable after closure.
   When fencing wins first, require `409 stale_lease` and no new claim
   record or assignment.

#### WK-03

**[Finish accepted runs before shutdown](../behaviour/workers.md#draining-on-shutdown)**

Run `share --max-parallel 1 --drain-on-stop` with one live job and one queued.
Race a fresh submission against the first Ctrl+C at the admission commit lock.
When acceptance wins, drop its reply, replay the original key, recover its
receipt and run it once. When drain wins, observe `409 share_offline` and
zero new queued rows. Drop the drain reply after commit and repeat it for the
same lease. Renew once with the field omitted and see `draining: true`,
`ready: true` and an authorized description with `online: false`.

Verify every accepted job finishes under the same lease. Delay log closure for
one and result finalization for another. After an empty claim, confirm the
worker still waits for both deliveries and renews the lease. Complete them,
including a finalized incomplete result, and observe lease release, exit 0 and
the `drained: true` result in JSON mode. Collect as a recipient after worker
exit.

Repeat with an unresolved assignment and press Ctrl+C twice. Verify exit 130
with no cancellation, retention of the queued run and recovery of the original
assignment on the next start. Require `draining: false` on the successor
lease and confirm admission resumes after recovery. Replay a drain request
with the prior lease ID and require `409 stale_lease` with the successor
lease and its admission unaffected.
Separately expire the lease during a drain. Verify exit 1 and preserved work,
with no change to the launch count.

#### EX-01

**[Invoke a local program](../interfaces/execution.md#invocation)**

Run hello-world, the compiled counter and binary image example. Check two absolute arguments, scratch cwd, EOF on stdin, run variables, separate streams, absence of service secrets and byte equality of each expected tree. Run two concurrently with identical filenames and verify isolation.

Start a fresh worker with `--max-parallel 1` and hold the first local process
open. Accept a second submission while the first runs and verify it stays
unassigned. Once the first terminal report commits, observe the second
assignment and launch. Try `--max-parallel 0` and verify exit 2 with no change
to the saved count or share state.

#### EX-02

**[Resolve the requested runtime](../interfaces/execution.md#python-resolution)**

Try missing Python, a mismatched minor and a changed interpreter after activation. All prevent executing the wrong binary. Restore the recorded runtime and prove the original pin is usable without installing packages.

#### EX-03

**[Supervise interrupted local work](../interfaces/execution.md#local-execution)**

Disconnect the CLI after started.txt appears, edit the candidate into an invalid manifest and restart. Recover the original process and logs, allow cancellation, deliver its result exactly once and keep serving the last valid release. Simulate a reused PID and observe no signal to the unrelated process.
Recover a live direct process in the [worker-state backup case](#recover-from-a-worker-state-backup).

#### EX-04

**[Track external work through hooks](../interfaces/execution.md#external-execution)**

Exercise queued, running, malformed status, unknown, then terminal. An ambiguous launcher exit never starts another job. Confirm status and cancel receive exactly one run path. Interrupt fetch, retry it in the same workspace and verify stable output bytes.

Exercise a budgeted external workflow with a cancellable fixture using
the same hooks. Keep the assigned job queued past the budget duration and
require a null deadline. In one case return the original `started_at`
with `running` and verify the deadline uses that start. Repeat with only
`state` and verify the deadline starts at the first running commit while
`Run.started_at` stays null. Verify expiry calls the existing cancel hook
for the verified original execution and waits for terminal evidence.
Reject an execution budget on an external publication without `hooks.cancel`
before registration.

Use a controlled external launcher to exercise submission failure. First,
prove the submission command never started and persist the failure under
the original intent. Require `failed` from the status hook before and after
a restart, with zero backend starts. Separately let submission start and
lose its reply. Return `unknown` while the original outcome is unconfirmed,
including when a backend lookup returns nothing. Recover only the original
job when authoritative evidence appears. Check one submission attempt and
verify that the worker observes both outcomes through the generic status hook.

With `--max-parallel 1`, accept two jobs. Keep the first job queued in the
external scheduler, then report unknown. Confirm the second remains unassigned
through both observations. Confirm the first job has ended and observe one
launcher invocation for the second after the terminal report commits.

Repeat the unknown and recovery parts of the [worker-state backup case](#recover-from-a-worker-state-backup)
with a controlled author launcher. Expose a matching job through the
original run's hooks after an inconclusive lookup. Require exactly one
backend submission and recovery of that job.

### Requeue the original external job

1. Use controlled author hooks to verify the original job first running
   and then pending again. Set one worker slot and accept a second run.
   Require `queued` at a higher observation revision for the first run,
   with its original assignment, start time and log offsets. Require a
   null finish time. Delay an older `running` reply and require status to keep
   the newer queued observation. Retry the requeue report on the same
   lease and check the revision remains fixed. Have the original job run
   again and eventually terminate. Count one launcher invocation and one
   backend submission for that job. Require the second run to stay
   unassigned until the first is confirmed terminal.
2. Give the status hook a lookup that finds a different job or
   inconclusive evidence. Require `unknown` and keep the original
   assignment. Restore evidence that the original job is waiting again.
   Verify recovery to `queued` under the same identity and clear the open
   recovery window.
3. Repeat with a state-only status hook and an execution budget. Keep
   `started_at` null and the first running observation's recorded deadline
   fixed across requeue and worker restart. Let the deadline pass while
   the original job is queued again. Require the ordinary durable budget
   cancellation request and delivery to that job through its cancel hook.
   In another case leave a recipient cancellation pending through requeue.
   Preserve the request and verify its eventual disposition from terminal
   evidence. Keep the worker slot until confirmed termination in both cases.

#### EX-05

**[Qualify external execution in a real environment](../interfaces/execution.md#external-execution)**

Use the [external execution journey](#external-execution-journey) with the
author's launcher and hooks. Prove a single backend attempt, recovery after
a lost reply and verified collection with accurate outcomes. Record the
backend and exercised hooks with the qualification evidence.

#### RN-01

**[Admit atomically and replay](../behaviour/runs.md#admission)**

Race duplicate submissions, including a retry after the share changes version. Exactly one queued row and one receipt exist. A changed body on the committed key conflicts. Inject a rollback at attachment and see neither a partial run nor an attached input.

Race a verified publisher email update and acceptance in both commit
orders. Require `Run.publisher` to hold the bound publisher's account ID
and the verified email at the acceptance commit. Replay the accepted key
after another account email update. Require the original receipt and the
same recorded publisher in subsequent observations. Require the description
from the accepted version after a later activation and acceptance replay.
Reject a submission containing a caller-supplied publisher or description
before it creates a run.

Submit directly with a declared parameter default left implicit. Read the
accepted input metadata and require the materialized value from the pinned
version. Replay the submission after activating a version with another
default. Require the original receipt and the same accepted input metadata.

#### RN-02

**[Cancel durably](../behaviour/runs.md#cancellation)**

Race claim with cancellation. Pre-claim cancellation returns a closed log and finalized empty incomplete manifest. After claim, disconnect and repeat cancellation. One durable request survives. Unsupported cancellation exits 1. Natural completion remains successful with superseded disposition.

Exercise repeated cancellation and terminal observation in the
[service ID case](#logs-and-cancellation-from-another-machine).

Run a cancellable publication with a five-second execution budget and one
worker slot under a controlled clock. Verify its deadline uses the proven
start. Restart before expiry and recover the same deadline under the
same pinned version. Reject a premature expiry report. At the deadline,
drop the successful expiry report reply and replay it. Require one
committed budget request time and ordinary pending cancellation. Once
delivery is acknowledged, replay the expiry and verify it leaves that
delivery unchanged. While execution is
still live, keep the slot occupied. Confirm termination and collect the
available files with the actual outcome.

Race expiry against natural completion in both orders. When expiry
wins, report the confirmed terminal outcome and the corresponding
cancellation disposition. When a terminal report wins, preserve it
and its finalized result. Reject an expiry report from a stale lease.

#### RN-03

**[Distinguish outcome and delivery](../behaviour/runs.md#delivery)**

Delay manifest delivery after termination. A watch exits, a nonwaiting
collection returns 3 and a waiting one stays pending. Publish a verified
failed partial result, then collect with exit 0. Preserve failed,
complete=false and collection=verified independently. Require the pinned
description in the saved run record with the partial result.

Submit the failing recovery fixture with `--wait --require-success`. Require exit
1 after collecting the exact partial digest. In JSON, require one `error` with
`code: "success_required"`, `retryable: false`, the receipt, run path, failed
observation, `result.complete: false` and `collection: "verified"`. Resume that
run with both flags and require the same outcome, receipt and bytes with one
acceptance and launch. Also run a successful program that omits a required
output. Require exit 1 with `state: "succeeded"`, `result.complete: false`
and a verified collection.

Run the failing fixture with `--wait --wait-timeout 1s --require-success`. Hold
result finalization until the budget expires and require exit 3. After
finalizing the result, resume with both wait options and `--require-success`.
Require the usual `success_required` exit 1 after verifying the partial
result, with the original receipt.

Run the [two-share handoff](#two-share-handoff) to verify the strict result
boundary when one share's output becomes another share's input. Check
[out-of-order run observations](#out-of-order-run-observations) across lease
loss, recovery and independent delivery commits. Exercise
[automatic recovery closure](#automatic-recovery-closure) in the waiting CLI commands.

#### RN-04

**[Limit waiting runs per share](../behaviour/runs.md#waiting-run-limit)**

Start with `share --max-parallel 1 --max-queued 2`. Leave one assignment
in `queued` while it awaits a confirmed start and one run unassigned.
Submit two valid fresh requests as different grantees for the last waiting
place. Require one accepted receipt and one `409 queue_full` with
`retryable: true`. Check the refused request has neither an accepted run
nor attached inputs. Confirm the already assigned run used only a job slot.
A caller without a grant receives the ordinary access denial.

Run `submit --wait` against the full queue and require exit 1, one JSON
`error` event and a prepared local run reference. Replay a committed key
while full and recover the same receipt. Race a claim and, separately,
pre-assignment cancellation against admission at the limit. Test both commit
orders. Once a place opens, use `submit --resume` and check exactly one
acceptance for that key. Require the original request, frozen inputs and
verified uploads to be reused.

Restart with the flag omitted and confirm the saved limit in the ready
response. Lower the cap to one with two runs still waiting, including one
from a previous version. Verify both still run in usual order and fresh
admissions resume only below the new limit. Restart with
`--max-queued unlimited` and observe null and ordinary admission. Reject
invalid CLI values before mutation, verify an exact repeated acquisition
after a lost reply and reject a stale generation's attempt to change the
limit. Exercise [worker outages before claim](#unclaimed-runs-during-worker-outages)
with a full queue and verify that automatic cancellation releases the place.

#### LG-01

**[Reconnect logs and report truncation](../behaviour/logging.md)**

Split arbitrary bytes across streams and pages. Drop the append reply and disconnect a follower mid-page. Observe each offset once in order during that follow. Verify stream filters, empty pages, literal marker text, forced truncation at the configured boundary and final closure.

Exercise cursor recovery without a workspace in the
[service ID case](#logs-and-cancellation-from-another-machine).

Direct one stream to a terminal and the other to a pipe. Include terminal
controls, invalid UTF-8 and a multibyte character split across two records.
Require visible escapes only on the terminal, byte-identical pipe output
and exact base64 in JSON. Verify the same terminal escaping for a published
description while preserving its line breaks. With a small test spool
budget, fetch many small records across pages. Check one complete finite
JSON record when they fit and exactly one `log_output_too_large` error
when they do not. Inject a page failure and an interruption before stdout
and verify there is no partial result or named spool file left. Fetch the
same oversized history through `logs --follow --json` and compare the
record bytes and final event.

### Files and protocol

#### IO-01

**[Validate portable paths](../interfaces/inputs-outputs.md#paths)**

Try parent traversal, a drive prefix, non-NFC names, a folded collision, file-as-parent, a swapped symlink, hard link and FIFO at each data boundary. Reject every unsafe entry. Observe zero reads and writes beyond the trusted roots.

#### IO-02

**[Preserve complete directory trees](../behaviour/transfers.md#freeze-before-sending)**

Use directories with nested equal basenames, a zero-byte file and nested empty directories. Compare every path, kind, size and digest through snapshot, worker, output, collection and export. No transfer metadata is present in any data tree.

#### IO-03

**[Resume verified multipart uploads](../interfaces/api.md#transfer-protocol)**

Exercise the transfer boundary matrix. Drop reservation, part and completion replies. Inspect verified receipts and send only missing parts. A different repeat conflicts. Whole-object mismatch prevents attachment. Expired unattached data can be restored only under the exact original authority and blob ID.

Give the CLI valid declared inputs whose combined entry count or byte total
exceeds the per-run cap. Require refusal before any upload reservation. Use
synthetic metadata for upper byte limits and keep each file within its
individual cap in the aggregate cases. Lower the disposable site's hard
storage budget and try to reserve an individually valid file larger than
that budget. Require `413 limit_exceeded` before a reservation or storage
allocation is created. Race two legal reservations for the last available
bytes. One commits and one returns retryable `503 unavailable` with
`Retry-After`. Verify that verification and attachment do not double-charge
or free the original reservation. Release space through automatic expiry
and confirmed cleanup, then retry the refused operation with its original
key and require one reservation.

Using the authenticated API directly, send an inventory exceeding the
entry count or total byte limit to run admission and to result finalization.
Require `413 limit_exceeded` with no accepted run or finalized result for
the rejected request and zero new blob attachments. Verify that previously
accepted records and their attachments remain intact.

Configure a small input byte limit on an authorized fixture share and
verify the effective byte value in `describe` and the author's ready
event. Give it two individually valid files with identical bytes at
distinct paths. Accept at the exact combined total. Lower the cap by
one byte and require the same files to be refused before upload. For an
authenticated API submission using independently verified files, require
`413 limit_exceeded` and no accepted run or attachments.

Restore the cap and pause a new prepared CLI submission after verified
uploads. Restart the worker with a cap below its total and make the same
version ready. Release the
held submission and require the service error, the saved local reference
and unchanged frozen inputs and request key. Replay a run accepted before
the reduction and require its original receipt. Restore the cap, then
resume the refused request and require one accepted run using the original
verified uploads.

Interrupt submission after an upload reservation and before posting the
acceptance request. Lower the cap and resume the frozen run. Require local
refusal before sending another part or reservation and preserve its frozen
identity.

Repeat an acquisition after a lost reply. Verify the cap survives an
ordinary restart and reject changes requested under a stale generation.
With a zero-byte cap, allow an inventory of empty files and reject
a file containing one byte. Restart with `--max-input-bytes default`
and require the 1 TiB effective limit.

#### IO-04

**[Verify downloads and exports](../behaviour/transfers.md#download-collect-and-export)**

Break the second range, alter the saved prefix and resume. Reject a wrong Content-Range and digest. Restore correct bytes and complete without downloading verified files again. Race creation of a conflicting destination. Preserve its bytes, canonical output and receipt. After removal, export successfully.

Export a terminal run's finalized result while log closure is pending.
Save the exact output digests and the export's `run.json` bytes. Close logs
and refresh the canonical run so it records the higher revision and expiry.
Repeat `collect RUN --output DIR`. Require exit 0, the original export
record byte for byte, and matching verified output bytes. Verify all
retained entries without fetching matching blobs again. With a separate
copy, remove one output entry and require the retry to restore it from
the canonical bundle and preserve the export record. Repeat with a changed
output file, an export from another run and a record with a different
finalized result. Give the earlier snapshot the latest revision to exercise
an equal-revision conflict. Require exit 1 and preserve each conflicting
destination.

On a waiting submission with a finalized result, block the download after
one range is durably checkpointed. Let the wait budget expire. Require exit 3,
the original receipt and no partially downloaded file at its final path.
Use `collect RUN --wait` and verify that it requests only missing ranges
and installs the expected bytes after full verification.

On a finalized directory example run with no local outputs, use
`collect RUN --file digests/nested/top.txt`. Compare the selected file with the
[reference digest](../examples/directories/expected/digests/nested/top.txt).
Require blob reads for that file only, with just its parent directories
created. Require exit 0, `collection: "partial"`, the complete service manifest
and the selected local `file_path` in JSON. Repeat and reuse matching bytes.
A missing entry, a directory or an unsafe path fails with exit 2 before blob
reads. Combining `--file` and `--output` in workspace mode also exits 2.
Run full collection and require the complete verified output tree without
downloading the matching file again. Repeat the selective request after full
verification and preserve the verified collection when the selected file
still matches.

#### IO-05

**[Retain partial outputs safely](../interfaces/inputs-outputs.md#inventory-and-finalization)**

Use recovery with a nonzero exit and long-running cancellation after one file. Collect safe declared files only. A successful program missing a required output also has complete=false. Replaying a different final manifest conflicts.

Use a successful fixture with a declared `report.txt` containing `ok` and LF,
and a declared `archive.bin` one byte above the per-file cap. Exercise the
archive length with synthetic metadata. Submit with `--wait --require-success`.
Require the owner's diagnostic to identify `archive.bin`, its length and
the limit. Observe zero upload reservations or transferred bytes for the
archive. Require a finalized result containing only the report with
`state: "succeeded"`, `complete: false`, verified report bytes and exit 1.
Repeat with an optional archive slot and require the same incomplete result.

Use a successful fixture with required `z-report.txt` and an optional
`a-details/` directory of 9,999 tiny files named `f0001.txt` through
`f9999.txt`. The output has 10,001 eligible entries including the directory.
Require the report, directory and first 9,998 children, even when the
filesystem enumerates them in reverse order. Require the usual sorted
manifest. Verify the author warning names the run and entry cap, reports
one omission, and points to private diagnostics identifying `a-details/f9999.txt`. Observe zero reservations
for that file. Repeat at a nested directory boundary and verify all retained
entries have their parents.

Separately exercise the byte cap with synthetic lengths. Leave a positive
byte allowance smaller than the per-file cap after selecting required
outputs. Use the remaining allowance plus one byte for the first optional
file, the exact allowance for the next, and a zero-byte file after that.
Require the last two files to fit. Check the byte-limit warning and omitted
path and keep each file's size within its individual cap.

Interrupt delivery after the selection is frozen, change the output tree
and resume. Require the same retained paths, bytes and omissions. Finalize
with `state: "succeeded"` and `complete: false`. Collect exactly the retained
files and verify them. With `--wait --require-success`, require exit 1
with `success_required` after verification.

Set a small share output cap and accept a run while holding its claim.
Use a fixture with a required report and an optional archive whose
combined bytes fit that cap. Lower the cap to the report's length and
start a successor lease on the same version. Accept a second run with
identical inputs. Require the first assignment to carry the old cap and
deliver both files. Require the second to carry the new cap, retain the
report, set `complete: false` and reserve no upload for the archive. Check
the author's warning and private omission diagnostics, and show each
accepted cap in `status RUN --outputs`.

Under a separate disposable assignment accepted with the smaller cap,
raise the share setting again before finalizing. Use verified files to
propose a total above the recorded cap and within the current share
setting. Require `413 limit_exceeded` with no committed result or output
attachments. Retry with a bounded manifest and verify the resulting
files. Repeating the successful finalization recovers the same manifest.

#### IO-06

**[Expire and reclaim safely](../behaviour/retention.md)**

Advance a controlled clock across upload inactivity, unattached verification and finalized retention deadlines. Race cleanup with attachment. Keep live references and runs without a due expiry intact. Expired run access returns 410 and exact acceptance replay never launches again.

Commit terminal confirmation and the result while holding log closure.
Require a null `Run.expires_at`. Close logs at a known server time and require
the recorded deadline exactly 30 days later under the default policy. Repeat
with log closure before
result finalization, and prove that the later server commit sets the
deadline even when the reported process finish time was earlier. Download
an output and confirm the deadline remains fixed. Verify that an authorized
`GET /runs/{run_id}` returns the deadline just before expiry and
`410 run_expired` at expiry. Repeat normal completion with an independently
configured retention duration and verify it takes effect for new deadlines.

### Automatic recovery closure

1. Configure a two-hour recovery interval and a five-day retention interval
   on a disposable service with a controlled clock. With a live ready lease,
   confirm that an unassigned queued run and a run with confirmed `running`
   have no recovery deadline. Expire the worker lease at a known time and
   require `unknown` and `reason: "execution_or_delivery"` on the assigned
   run, with a deadline two hours after recording the uncertainty.
2. Exercise an exact replay, a lease renewal and status polls during that
   window. Check that they preserve the deadline. Commit new delivery
   progress before the deadline and require the new deadline two hours after
   that commit. Reconfigure the durations and restart the service. Require
   the open window and its extensions to retain the original duration,
   and require a subsequent new window to use the new policy. Resolve a
   separate unknown execution with fresh running evidence and check that
   its open window clears.
3. Control lock ordering and database time. Commit progress just before
   the deadline in one order and require pending maintenance to observe
   the extended deadline. In the other order, process a late write at the
   deadline before maintenance runs. Require `409 recovery_closed`, one
   committed closure, the preserved execution state and an expiry based
   on the current retention setting and the closure commit. Repeat late
   writes and cancellation. Require the same expiry and audit event.
   Replay an accepted key and require the original receipt and no launch.
4. Require the closed disposition and recorded timestamps in status and
   listing. Require `status --watch` to finish and `logs --follow` to
   emit the retained prefix before finishing. Without a finalized result,
   require waiting submission and both collection modes to exit 1 with
   `recovery_closed`. On the nonterminal run, require waiting cancellation
   to finish with that same error.
   Repeat with a terminal run that has a finalized result and stalled log
   delivery. Verify exact result bytes remain independently collectable.
   Changing the policy again preserves the recorded expiry. At expiry
   require `410 run_expired` and reclamation through normal cleanup.

### Unclaimed runs during worker outages

1. Configure two days for recovery and five days for retention. Leave a
   run queued and unassigned with a live ready lease and all worker slots
   occupied. Require no recovery deadline. Repeat under a live ready drain,
   then release that lease and record the outage.
2. With a separate run, let a ready lease expire at a known time and delay
   maintenance. Require the queued observation to keep its version and show
   `reason: "worker_unavailable"` with a deadline two days from the lease's
   expiry. Acquire and renew an unready successor lease, restart the service
   with a different recovery duration and require the first deadline to stay
   fixed. Make the worker ready just before the deadline. Keep the run
   unclaimed until after the old deadline and require the same queue order,
   no recovery window and a later successful claim with the original pin.
3. Race a due closure with readiness restoration and a claim using a
   controlled clock. If readiness commits before the deadline, require
   eligibility at the original queue position even when the first claim is
   later. Repeat with readiness restored at the deadline. In either lock
   order, including with maintenance paused during the claim, require one
   automatic cancellation and audit entry, no assignment or launch, null
   start time, a closed empty log and a finalized empty incomplete result.
   Set expiry to five days from the closure commit. Require both timestamps
   in the new observation revision. Check the original submission key still returns the queued
   receipt. A late claim cannot select the cancelled run.
4. Require the original submitter's fresh `runs` listing and local
   `status` to explain that the worker stayed unavailable and the run never
   started. Read the same reason via the API. Collect the verified empty
   result by either collection mode and check that waiting submission
   with `--require-success` exits 1 with `success_required`. Repeat an
   ordinary pre-assignment cancellation before the outage deadline and
   require the open window to clear.

#### AP-01

**[Conform to the HTTP contract](../interfaces/api.md)**

Validate all operation examples and responses against OpenAPI. For every operation exercise the allowed principal, an unauthorized principal and malformed input. Test unknown fields, wrong scopes, expired cursors, invalid ranges, retry hints and error redaction. Reject unsupported API majors without mutation.

Use low disposable rate and bulk concurrency limits. Race requests from
the same account across service instances and prove the configured budgets
apply to the whole deployment. Check `429` for rate pressure and `503` for
bulk concurrency pressure, both with `Retry-After`. Renew a live worker
lease during the test without waiting for a bulk transfer slot. Finish an
in-flight transfer and verify an exact retry can proceed without operator
action.

### Restore a service backup

For [IO-06](#io-06), create an isolated backup with an accepted queued pin
and an upload whose completion reply was lost. After the backup, revoke an
invitation, accept work with a saved key and expire a retained run. Restore
against the later recovery checkpoint while the service is fenced. Require
the restored pin, one verified upload under its original identity, denial
for the revoked invitation, and the original acceptance receipt on replay.
Verify expiry and its tombstone survive, old leases cannot write and no
replay creates a second run or launch. Make part of the authority history
unavailable in a separate attempt. Require the restore verifier to report
the evidence gap and leave the deployment fenced.

## Exit criteria

Record core and external execution qualification separately for the exact
CLI and service revisions. Both use the supported CLI, authenticated service
and real storage. Exercise allowed, unauthorized and malformed API requests.
For each profile retain the tested cases, environment, outcomes and exact
contract revisions. Schema validation and direct program runs are supporting
checks. End-to-end qualification requires evidence from the paired product.

### Core qualification

Run the [seven direct examples](../examples/README.md) through the paired
product. Cover every catalogue case for private sharing, direct execution,
transfers, recovery and the shared HTTP contract. Apply the
[storage boundary cases](../behaviour/transfers.md#boundary-cases) and all
relevant failure and authorization cases. Include the
[service backup restore drill](#restore-a-service-backup) for IO-06.
External-only cases [EX-04](#ex-04) and [EX-05](#ex-05) belong to external qualification.
A failing or blocked core case holds core qualification open.

### External execution qualification

Require the shared core evidence for the same pair. Exercise
[EX-04](#ex-04) and [EX-05](#ex-05) and the external execution branches of the
shared cases, including recovery, cancellation and result delivery. Use a
real author-chosen environment for EX-05 and record which backend and hook
capabilities were exercised. An external case that is failing or blocked
holds the associated external claim open. Use the core evidence for claims
about core sharing and direct execution.
