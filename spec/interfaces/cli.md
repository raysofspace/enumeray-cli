# Enumeray 2 command reference

Run one foreground process to share a program. Submit once per new run. The two sides use separate working directories and outbound connections. See [configuration](configuration.md) for deployment settings, login and environment, and [workspace](workspace.md) for every path written.

## Grammar

```text
enumeray [-C DIR] [--json] COMMAND
enumeray [-h | --help | --version]

share [PATH] [--name NAME] [--with EMAIL] [--max-parallel COUNT]
      [--max-queued LIMIT] [--max-input-bytes LIMIT] [--max-output-bytes LIMIT]
      [--drain-on-stop]
shares
describe SHARE
init SHARE [PATH]
submit [SHARE] [--name NAME] [--inputs DIR] [--set KEY=JSON]...
       [--invite-file PATH] [--expect-version VERSION_ID]
       [--wait [--require-success] [--wait-timeout DURATION]]
submit [SHARE] --validate-only [--inputs DIR] [--set KEY=JSON]...
       [--expect-version VERSION_ID]
submit --resume RUN [--wait [--require-success] [--wait-timeout DURATION]]
runs
status [RUN] [--watch | --outputs]
status --run-id RUN_ID --outputs
logs [RUN | --run-id RUN_ID] [--follow] [--stream stdout|stderr|all]
cancel [RUN | --run-id RUN_ID] [--wait]
collect [RUN] [--output DIR | --file OUTPUT_PATH] [--wait]
collect --run-id RUN_ID [--output DIR] [--file OUTPUT_PATH] [--wait]

auth login
auth status
auth logout
access invite SHARE EMAIL
access list SHARE
access accept --invite-file PATH
access revoke SHARE EMAIL
```

Uppercase terms stand for a single shell argument. Brackets mean optional and `...` permits repetition. Only `--set` repeats. Support both `--option VALUE` and `--option=VALUE`. Options may follow positionals. `--` ends option parsing. Reject duplicate singleton options, conflicting modes, unknown flags, missing values, surplus arguments and absent commands with exit 2. No prefix matching. All commands accept `-h` or `--help` without authentication or filesystem mutation. `--version` prints the installed CLI version and supported API major.

Global `-C DIR` selects an existing directory before resolving relative command paths. Resolve a relative `DIR` against the caller's current directory, which is also the default when `-C` is omitted. `--json` selects the [automation contract](#automation). Both global flags work before or after a subcommand. Normal commands need no confirmation after sign-in. Never infer a different account or origin from an argument.

* `SHARE` is the opaque reference printed on activation, e.g. `sh_0123456789abcdef0123456789abcdef`. A display name, path or URL cannot select a share.
* `VERSION_ID` is a canonical lower-case UUID such as the `version_id` reported by `describe`. Reject an invalid ID as an invocation error.
* `RUN_ID` is a canonical lower-case service run UUID, such as a run ID printed by `runs`. Use `--run-id` as the sole run selector with the signed-in submitter on the configured service. An invalid UUID or a simultaneous local `RUN` selector exits 2 before service requests or workspace changes.
* `RUN` is an exact workspace-local ID or alias. No prefix, directory timestamp, global search or implicit most recent run. When one run is required and the count differs from one, report available references with exit 2. An explicit unknown or ambiguous reference also exits 2.
* A display `NAME` is a nonblank string of 1–120 characters without control characters. A run alias follows [workspace rules](workspace.md#identity). A mailbox must satisfy the [access rules](../behaviour/access.md).
* `PATH` and `DIR` may be absolute or relative. The CLI must detect unsafe paths and collisions **before** replacing or transmitting any affected file.
* `OUTPUT_PATH` is an exact, case-sensitive relative file path in the run's manifest. Apply the [portable path rules](inputs-outputs.md#paths).

## Sharing

### share

Use `PATH` or `.`. Require a trusted host and writable private state. Lock the project binding. To publish, validate [publication.json](publication.md), resolve the runtime, stage the declared release, run any required trial and activate. Print the stable share reference, active version, display name and availability as soon as ready. Continue serving in the foreground. An already serving process rejects a second local instance.

To update, stop and restart `share` in the same project with its private
state. Resume a usable active release before reading the edited project.
If the active release cannot run, stage and test the replacement while
admission is closed. Report the active version when it becomes available
and report the replacement after activation. [Update procedure](../behaviour/sharing.md#publish-an-update)

`--name` supplies a display name on successful activation. Without it, preserve the current display name, using the manifest name initially. `--with` creates a private invitation after activation, writes it exclusively and reports its path. If invitation creation or handoff fails, report the completed activation and the failed step separately. Preserve the active serving loop and provide the `access invite` recovery command. A fatal start failure exits 1 or 2. By default Ctrl+C closes admission, detaches safely and exits 130. [Sharing lifecycle](../behaviour/sharing.md)

`--max-parallel COUNT` sets the number of job slots for the bound share. Use ASCII decimal digits for an integer from 1 through 4,294,967,295. An invalid value exits 2 before changing local or service state. The first start defaults to two slots. Later starts keep the saved limit unless given a new count. The worker applies the limit across versions of the share. Admitted runs wait in the service queue when all slots are occupied. See the [capacity rules](../behaviour/workers.md#parallel-job-limit).

`--max-queued LIMIT` caps the number of accepted runs waiting to be claimed
for this share. Use ASCII decimal digits for an integer from 1 through
4,294,967,295, or the literal `unlimited` to clear the cap. Invalid values
exit 2 before local or service changes. By default a new share has no cap.
Restart the worker with the flag to set or clear the saved limit. An
ordinary restart uses the last committed limit. Report the effective limit
with the share's ready announcement. See the [admission rules](../behaviour/runs.md#waiting-run-limit)
and [lease configuration](api.md#configure-the-waiting-run-limit).

`--max-input-bytes LIMIT` caps total input file bytes per run for the bound
share. Use ASCII decimal digits for an integer from 0 through
1,099,511,627,776, or the literal `default` to restore the 1 TiB service
ceiling. Invalid values exit 2 before local or service changes. Restart
with the flag to set or clear the saved cap. An ordinary restart uses
the last committed setting. Report the effective cap with the share's
ready announcement. See [input byte limits](../behaviour/transfers.md#input-byte-limit)
and [lease configuration](api.md#configure-input-and-output-byte-limits).

`--max-output-bytes LIMIT` caps total output file bytes per run for the bound
share. It accepts the same byte count and `default` syntax as
`--max-input-bytes`. Restart with the flag to set or clear the saved cap.
Report the effective cap with the share's ready announcement. Each run
uses the output cap recorded at acceptance. See the [output selection rules](../behaviour/transfers.md#apply-aggregate-output-limits).

When an output cap causes omissions, show the [output limit warning](../behaviour/transfers.md#apply-aggregate-output-limits) on the author's diagnostic stream. Use stderr in human and JSON modes. See the [author guidance](../examples/README.md#output-limits-for-shared-programs).

With `--drain-on-stop`, the first Ctrl+C while serving an active version
closes admission and keeps the worker running for all accepted work, including
unassigned queued runs. Once every accepted run has a confirmed terminal state,
closed logs and a finalized result on the service, release the lease and exit 0.
A second Ctrl+C, including while waiting for the admission cutoff to commit,
detaches safely and exits 130. A first interrupt before serving also detaches.
Loss of authority before the work is settled or failure to confirm release exits
1 with any unfinished work preserved for recovery. The option applies to this invocation.
[Shutdown protocol](../behaviour/workers.md#draining-on-shutdown)

### shares

List the published shares the signed-in account owns or can access on the
configured service. Read every page of the [share listing](api.md#list-accessible-shares)
before reporting the result. Order by display name in UTF-8 byte order, then
by share reference. Show the name, verified publisher email, online or
offline status, and full reference for each share. Use the reference with
`describe`, `init` or `submit`. The command reads service metadata from any
directory. An empty list exits 0.

### describe

Read the current authorized description including reference, version, name, availability, cancellation capability, parameters, defaults, required slots, declared outputs and the effective input and output byte limits. Show the publisher's verified email, both file byte limits and any configured execution budget in human output. The JSON description includes the publisher's account ID and verified email. Show the version's [recipient guidance](publication.md#recipient-guidance) from `description`. Works offline with respect to the worker while the service is reachable. Requires prior redemption or ownership. Never expose source, hooks, host paths or secret settings.

### init

Fetch the description and prepare `PATH` or `.`. Create missing parents, default binding, `inputs/`, a JSON object of available defaults, empty required directory templates and empty required file templates. Report created and preserved paths and inputs to fill. Empty files are valid data, so always draw attention to placeholders. Skip optional slots. Preflight incompatible bindings, unsafe paths and file/directory conflicts. Preserve existing editable bytes even if validation will later fail. Repetition is safe. No run is created.

On successful initialization, include the nonempty `description` from the
version used to prepare the workspace in the human-readable report. Keep its
line breaks so recipients can copy worked examples.

## Submission

### submit

A fresh submission uses explicit `SHARE` or the saved workspace default. If both are missing exit 2. With `--invite-file`, require the selected share and configured origin to match the private file and redeem before describing. A fresh explicit share overrides a saved default for this run only. Save the first default when its first local snapshot commits.

1. Read a fresh authorized description of the active version. If
   `--expect-version VERSION_ID` is supplied, compare it with the description's
   `version_id`. On mismatch, report both IDs in a non-retryable
   `version_changed` error and exit 1.
2. Check `online` from the same description. If false, report that the share is
   closed to new runs and exit 1 immediately, including with `--wait`. In JSON
   emit one local `error` with code `share_offline` and `retryable: true`.
   Perform both checks before reading or freezing inputs, allocating a local
   run or alias, changing the workspace default, uploading or posting a
   submission. Any invitation redemption has already happened.
3. Read `inputs/` or `--inputs DIR` using the selected version. A missing
   implicit root means empty inputs. An explicit missing directory is invalid.
   Parse optional `parameters.json` as a JSON object.
4. Apply repeated `--set KEY=JSON` in argument order, splitting only at the first equals sign. Each value is one JSON scalar. Last assignment to a declared key wins. Example `--set 'label="trial A"'`. Apply missing defaults, reject unknowns and validate the [effective inputs](inputs-outputs.md).
   Preflight the complete file inventory against the description's
   `max_input_bytes` using [the input limit rules](../behaviour/transfers.md#input-byte-limit).
5. Reserve a fresh ID and optional `--name` alias, freeze the effective bytes and save transfer state. In human mode, report the local reference and the verified publisher email from the description used for this submission on stderr. Explain that inputs pass through the service to that publisher's worker. Flush the notice before the first upload request, or before submission when there are no files. Recheck counted bytes in the frozen inventory before any upload. Upload only the snapshot. Persist the exact request and retry key before asking for acceptance.
6. Save the receipt and print the local ID, alias, run path, server ID and selected version. Default completion is acceptance. `--wait` continues as `collect RUN --wait` and returns its result, including partial files.

Bind the fresh request to the selected version. At admission the service
rechecks that version and availability. If the selected version is no longer
active, surface `version_changed`. To use the newly active version, review
its description and start a fresh submission. If admission returns
`share_offline` or `queue_full`, report the local reference and retain the
prepared request and snapshot for `submit --resume RUN`. For `queue_full`,
report that the waiting queue is full and exit 1 immediately, including with
`--wait`. In JSON emit one `error` with `queue_full`, `retryable: true`, the
service request ID and the local reference. Use the same behavior if a
resumed submission is refused. If the service refuses the run for exceeding
the current input byte limit, report its `limit_exceeded` error and the saved
local reference, and exit 1. Preserve the prepared request, frozen inputs
and upload references. An explicit resume can retry the same request after
the limit is raised. Use a fresh submission for edited inputs. See
[run admission](../behaviour/runs.md#admission).

After an interruption during preparation, use `status` to locate the durable bundle. If no freeze committed, start a new submission. `submit --resume RUN` reopens the existing record. Resume accepts `--wait` with optional `--require-success` and `--wait-timeout`, and global options. Validate the frozen bytes, resume transfers and retry the exact saved request if necessary. A receipt already on disk skips submission. If the receipt is missing and acceptance may have committed, replay the saved request and key before any availability check. A finalized local collection can be verified again. Each fresh run uses a new identity. [Recovery](../behaviour/recovery.md)

#### Validate inputs before submitting

`submit --validate-only` uses the ordinary share selection and
`--expect-version` check with a fresh authorized description. It works while
the share is closed to new runs. Sign in as the owner or accept the invitation
first. Use only the flags in this mode's grammar and the global flags. Reject
conflicting flags with exit 2 before reading inputs or changing state.

Read `parameters.json` and compute the [effective parameters](inputs-outputs.md#effective-values)
in memory as for a fresh submission. Check the selected input root and
inventory using the same [safe traversal and slot rules](../behaviour/transfers.md#freeze-before-sending).
Apply the [per-file and inventory limits](../behaviour/transfers.md#limit-checks),
including the description's `max_input_bytes`, to metadata from safely
opened entries. The author program checks the data
contents when it runs.

Exit 0 when the checks pass. Report the share, checked version and availability
from that description, plus every effective parameter and its source. Use
`set` for the last `--set` that supplies a key, `file` for a value from the
selected input root's `parameters.json`, and `default` for a value inserted
from the checked publication. Assign the source according to which step
supplied the effective value, even when two sources give the same value.
Omit optional keys for which the effective parameter object has no value.

In human output, show names in ascending ASCII order with their JSON
scalar values and source labels `--set`, `parameters.json` or
`published default`. For example, `max_kwh = 100 (parameters.json)`
indicates a value saved in the selected workspace.

Report invalid inputs with exit 2 and identify the affected parameter or
path when available. Keep the workspace and service access read-only.
Actual submission validates the version and inputs again.

#### Limit the wait for collection

`--wait-timeout DURATION` requires `--wait` on a fresh or resumed submission.
Use a positive integer in ASCII decimal followed by `s`, `m` or `h`, for
example `10m`. The converted duration must fit in an unsigned 32-bit count
of seconds. Reject invalid values or use without `--wait` with exit 2 before
local or service mutation.

Measure elapsed time with a monotonic clock. Start the budget when the CLI
saves the acceptance receipt or loads an existing accepted record on resume.
The budget starts after input preparation, upload and acceptance recovery.
It covers waiting for the run and its results, obtaining the local collection
lock, downloads and verification. Bound collection requests and retry delays
by the remaining time. If a retry would start after the deadline, let the
budget expire without sending it.

When the budget expires, stop collection requests and reads. Preserve the
receipt and verified download progress. Finish any atomic local update
already underway before releasing local locks. If this invocation has
finished verified collection, return its normal result. Otherwise exit 3
with collection pending and report the local run reference. The accepted
run continues under the normal execution and retention rules. Use
`collect RUN --wait` to continue. An operational failure or interrupt
observed before the deadline uses its usual exit status.

#### Require a successful run

`--require-success` requires `--wait` on a fresh or resumed submission. It
uses the normal wait and collection flow, including for external execution.
Propagate collection errors, interruptions and a pending exit 3 from
`--wait-timeout`. After collection, exit 0 only if the final observation has
`state: "succeeded"` and `result.complete: true`, and local `collection` is
`"verified"`.

If collection succeeds and the check fails, keep the collected files and
record, report the outcome, completeness and run path, and exit 1 with
`success_required`. In JSON, emit one `error` event with the completed
submission's receipt and collection fields, and set `retryable: false`.

### runs

List the signed-in account's retained accepted runs on the configured service.
Use [the run listing API](api.md#submit-list-inspect-cancel-and-follow) and
read every page in newest-first order. Show each run's service ID, share name
at submission, share reference, acceptance time, execution state and result
availability. Show the recovery state and UTC recovery deadline when open,
and the UTC download deadline when set. For `worker_unavailable`, report
that the run is waiting for its pinned version to become available on the
worker. After closure, report that it was cancelled before launch because
the version stayed unavailable. An empty list exits 0.
The command works from any directory and reads neither result files nor local
workspace records.

### status

Without a target, list every local run in directory order, including interrupted preparations and submissions. With a target, report one. Include local phase, receipt if any, version, observed execution and cancellation, timestamps, log closure, result availability, completeness and local collection status. When a refresh fails, mark that observation stale, retain the last data and exit 1. An empty workspace returns an empty list successfully.

For workspace-local runs, use the [merged run observation](workspace.md#merge-run-observations)
for status, cancellation waits and collection decisions, including
`submit --wait`. A delayed older reply uses the newer saved observation
for reporting. Apply the usual refresh failure rules when an observation
cannot be obtained or the service reports an access or expiry error.
For a run with an execution budget, show its deadline when recorded and
report when the budget requested cancellation. Show the UTC recovery
deadline while recovery is open. If recovery is closed,
show that disposition and the recorded download deadline with the execution state.
Use the same worker outage messages as [`runs`](#runs).

`--watch` requires one accepted run. Emit its initial merged observation,
then emit only revisions higher than the last emitted until terminal
execution or recovery closure. Do not wait for final files. Use the same
rule when the run is already terminal or recovery is closed. Ctrl+C ends observation only.

`--outputs` selects one run using the normal `RUN` rules and adds its finalized
output inventory to the human-readable status. Show the recorded output
byte limit when available. For a finalized result, show completeness and
each path and kind in manifest order, with the size in bytes for each file.
Report a finalized empty inventory explicitly. With no
finalized inventory, report delivery as pending while recovery remains
possible and as unavailable after recovery closes. Show the recorded
`expires_at` timestamp in UTC as the download deadline. If no deadline has
been set, say so. Use run metadata without downloading file contents.
Apply the usual stale observation rules.

#### Inspect outputs by service run ID

`status --run-id RUN_ID --outputs` works from any directory. Read
`GET /runs/{run_id}` with the signed-in submitter's access on the
configured service. Report the service run ID, execution status and the
same output details as workspace `status RUN --outputs`, including
pending, empty and unavailable inventories and the download deadline.
Read only service metadata and use no local workspace record. Return a
service error on denial or expiry. This mode requires `--outputs`.
Combining it with `--watch` exits 2 before a service request.

### logs

Select one accepted run by the workspace `RUN` rules or by `--run-id RUN_ID`.
With a service run ID, read `GET /runs/{run_id}/logs` from any directory
without using a workspace record. Apply the same submitter authorization
through retention, including after grant revocation.

Replay retained logs in service order. Default `--stream all` forwards
stdout and stderr separately, with diagnostics clearly distinguished.
Use [terminal-safe rendering](../behaviour/logging.md#rendering-and-bounded-json)
for a terminal destination and preserve raw bytes on redirected streams. The
other selectors emit only the selected stream to its corresponding descriptor.
Without `--follow`, drain through the initial high-water mark. `--follow`
continues until the service reports that the retained history is closed and
drained. Resume disrupted reads by cursor within the same invocation.
Report missing history explicitly. For `--run-id` in human `--stream all`
mode with both streams redirected, send diagnostics to the controlling
terminal when available. If no controlling terminal is available and a
failure occurs after any log bytes have been emitted, preserve the exact
bytes on both streams and return the failure exit status without adding
diagnostic text. Use `--json` for error details and recovery instructions
in this case. Before any log bytes have been emitted, report the error on
stderr if there is no controlling terminal. Ctrl+C ends following only.
[Log semantics](../behaviour/logging.md)

### cancel

Select one accepted run by the workspace `RUN` rules or by `--run-id RUN_ID`.
With a service run ID, send `POST /runs/{run_id}/cancel` from any
directory without using a workspace record. Apply the same submitter
authorization through retention, including after grant revocation.
On a lost reply, retry the same request for the same run ID.

Return the recorded cancellation and observed state. Repetition is safe.
Queued work without an assignment can finalize immediately. For assigned
work with no cancellation capability, report `cancellation_unsupported`
and exit 1. With `--wait`, poll `GET /runs/{run_id}` if the cancellation reply
is nonterminal. Report the confirmed terminal outcome, including normal
completion winning a race. In service run ID mode, validate each returned
observation against the selected ID. Use the highest valid observation
within the invocation under the
[revision comparison rules](workspace.md#merge-run-observations).
Ctrl+C leaves a recorded request durable. Cancelling a terminal run reports
that outcome without mutation. If recovery closes before terminal
confirmation, `cancel --wait` ends with `recovery_closed` and exit 1.
[Run states](../behaviour/runs.md)

### collect

For a workspace-local collection, require one accepted run. If execution is unfinished or the result is unfinalized, return 3 immediately unless `--wait` was supplied. Wait through unknown execution while observations remain available. Once terminal and finalized, a full collection verifies and installs every retained entry in `outputs/` and updates `run.json`, even after failure or cancellation. If recovery is closed and a finalized inventory exists, collect it while it is retained. For closed recovery with `result: null`, end any collection mode with exit 1 and the local error `recovery_closed` with `retryable: false`. Use the same rule in waiting submission. Reconcile retries against existing bytes. A file conflict exits 1 and preserves both the destination and resumable state.

Store the pinned version's description in `run.json` as
`observation.description`. For an empty result from a closed
`worker_unavailable` window, report the cancellation before launch in
human collection output, including collection by run ID and waiting
submission. Apply the normal exit status for an empty incomplete result.

`--output DIR` additionally creates a separate export containing
`DIR/outputs/` and `DIR/run.json`. A failed export preserves canonical
collection. Repeating the command succeeds when the saved record matches
the same run and finalized result and all retained outputs verify. Keep
the saved point-in-time record when a later observation changes, for
example after log closure. Report conflicting files or records with exit 1.
[Export retry rules](../behaviour/transfers.md#retry-a-workspace-export)

#### Collect one file

`--file OUTPUT_PATH` selects one regular file from the finalized result in
either collection mode. The normal pending, wait and recovery closure rules
apply. An unsafe path exits 2 before sending a request. A missing entry or
directory selection exits 2 before downloading file contents or changing
output paths.

For a workspace-local run, install the verified file under its canonical
`outputs/` directory and create any needed parent directories. Report its
local path on success. Use the normal conflict and resume rules. A later
full collection verifies the entire inventory and can reuse the selected file. See
[selective collection](../behaviour/transfers.md#selective-collection).

#### Collect by service run ID

`collect --run-id RUN_ID` uses the signed-in submitter's access to the run on
the configured service. Resolve it through `GET /runs/{run_id}` before
creating output paths. Use the normal pending, wait and recovery closure
rules. Report an inaccessible run or expired result using the service error. For repeated reads within this invocation,
keep the highest valid observation using the [revision comparison](workspace.md#merge-run-observations).
A saved recovery record remains a point-in-time record of the verified
files and includes the pinned version's description in `observation.description`.

Use `--output DIR` or, by default, `./RUN_ID/` as the results directory
for that execution. With `--file OUTPUT_PATH`, verify and install only
that file under the destination's `outputs/` and report its absolute path.
Resume the same command after an interruption. A full collection to the same
destination reuses matching verified files and ranges. It fetches the
[accepted input metadata](api.md#accepted-input-metadata) and publishes it
with the [result record](workspace.md#recovered-results) after verifying
the entire retained inventory. A selected-file collection leaves any
matching existing record in place and publishes no new record. Apply the
[recovery destination rules](../behaviour/transfers.md#recover-a-result-by-service-run-id).

Report the execution outcome, completeness, publisher email recorded at
acceptance and absolute destination on success.

## Account and access

| Invocation | Effect |
| --- | --- |
| `auth login` | Perform device sign-in, create or synchronize the verified account, save the protected credential, and return the account and service. |
| `auth status` | Report the configured origin and current verified identity or signed-out state. Absent credentials are a successful signed-out observation. Invalid stored credentials or failed verification exit 1. |
| `auth logout` | Clear the local session for this origin. Idempotent when absent. Report any remote revocation failure. |
| `access invite SHARE EMAIL` | Owner creates one recipient-bound file under the current directory's private invitation folder and prints its path and expiry. |
| `access list SHARE` | Owner lists all current pending invitations and granted addresses with status and applicable expiration. Drain every page. |
| `access accept --invite-file PATH` | Redeem for the signed-in verified recipient using the file's share. Report the reference. No workspace created. |
| `access revoke SHARE EMAIL` | Owner invalidates that recipient's pending invitations and active access. A repeat succeeds. Previously accepted work remains accessible to its submitter. |

## Automation

Use UTF-8. Human progress and diagnostics go to stderr. Structured stdout uses one compact JSON object followed by LF for a finite operation, including `submit --wait`, `collect --wait` and `cancel --wait`. Only foreground `share`, `status --watch` and `logs --follow` use JSON Lines. Flush each live event immediately. Raw program streams never mix with structured output. Use the
[terminal rendering and finite log spool rules](../behaviour/logging.md#rendering-and-bounded-json)
for untrusted human-readable text and finite `logs --json`. Once `--json`
is recognized, parse failures follow the same contract. Help and version are finite.

Every record has `command` (command words separated by spaces), `event` and `data` (object). Finite commands use `result`, `pending`, `error` or `interrupted`. Live commands emit the listed events, then a final `result` on normal stream end or `error` / `interrupted` on failure or interruption when writable. A nonfatal `candidate_error` or `invitation_error` event during sharing carries the error fields and leaves the prior healthy loop active. A final `result` for a watch repeats the last status data. A final `result` for a log follower contains `closed: true` and the nullable `truncated_at` offset. Omit inapplicable optional fields. Paths are absolute local paths. Types with capitalized names refer to [OpenAPI components](openapi.yaml).

| Command or event | Required data |
| --- | --- |
| `share` live | `ready` with `share, version_id, name, online, max_queued, max_input_bytes, max_output_bytes` when first available and again when a different version becomes active. A null `max_queued` uses the ordinary admission rules. `invited` with `share, path, expires_at` when requested. `availability` with `share, online` on change, including `online: false` on confirmed drain. After a successful drain, final `result` with `share, drained: true`. |
| `shares` | `shares` array of `ShareSummary` values in display order. |
| `describe` | The authorized share description from the service. |
| `init` | `share, path, created, preserved, missing`. Last three are arrays of relative paths or parameter keys. |
| `submit` in submission or resume mode | `local_id, path, receipt` (Receipt). With wait also include the collect fields. Include these same fields alongside the error fields on `success_required`. When a timed wait expires with collection pending, emit one `pending` record with `local_id, path, receipt, observation, collection`. Read `observation` and `collection` from the saved run record. `observation` is null until a `Run` has been saved. |
| `submit --validate-only` | `result` with `share, version_id, online` from the checked description, `parameters` (effective Parameters), and `parameter_sources` with the same keys and values `"set"`, `"file"` or `"default"`. Use empty objects for both parameter fields when there are no effective parameters. The `command` field is `submit`. |
| `runs` | `runs` array of `RunSummary` values in service order. |
| `status` with workspace-local runs | `runs` array, one entry per selected local record with `local_id, alias, path, phase, version_id, receipt, observation, collection, stale`. Watch uses `status` events with the same one-item array. `--outputs` uses the ordinary one-run response. The inventory is in `observation.result` and the nullable deadline is in `observation.expires_at`. |
| `status --run-id RUN_ID --outputs` | `result` with `run_id, observation` (Run). Use the `status` command field. The inventory is in `observation.result` and the nullable deadline is in `observation.expires_at`. |
| `logs` | `items` array of log records with `offset, stream, data` (base64) and `closed` boolean and nullable `truncated_at` offset alongside the array. Live `log` events contain a single record. On observing truncation, also emit `truncated` with `truncated_at` exactly once, regardless of filter. |
| `cancel` | `observation` (Run), including cancellation and outcome. Include `local_id` for a workspace-local selection or `run_id` with `--run-id`. Use the `cancel` command field for both modes. |
| `collect` with a workspace-local run | `local_id, observation, collection, path` and optional `export` path. On successful `--file` collection also include `file_path`, the absolute path of the selected local file. Pending reports the normal run fields with unfinished collection. |
| `collect --run-id` | `run_id, observation, collection, path`. Use the `collect` command field. `collection` is `"verified"` after a successful full collection, `"partial"` after a successful `--file` selection and `"absent"` when a result is pending. On successful `--file` selection include `file_path`, the absolute path of the selected file. |
| `auth` operations | `service, signed_in` and, if signed in, `user_id, email`. |
| `access invite`, `list`, `accept`, `revoke` | `share` and respectively `path, expires_at`, `items` array, `email` or `email`. |
| Help, version | `help` string or `version, api_major`. |
| Errors and interruptions | `code, message, retryable`, plus `request_id` for service errors and `local_id, path` when allocated. Include `runs` for partial status refresh failures. Redact secrets. |

```json
{"command":"status","event":"result","data":{"runs":[]}}
```

```json
{"command":"logs","event":"log","data":{"offset":0,"stream":"stdout","data":"b2sK"}}
```

## Exit status

| Code | Meaning |
| --- | --- |
| 0 | Requested operation completed. Inspect execution, cancellation and result flags separately. An unsuccessful program may still collect successfully. |
| 1 | Operational error, including denial, network exhaustion, missing state, corruption, unsupported cancellation or filesystem conflict. Also used for `success_required` after collection. |
| 2 | Invalid invocation, selection, project definition, runtime requirement or effective inputs. |
| 3 | Collection pending after a non-waiting `collect` or an expired `submit --wait-timeout`. |
| 130 | User interruption. Preserve identity, committed state and all resumable transfers. |
