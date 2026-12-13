# Execution contract

A worker launches only an owner's staged, pinned release under a trusted, low-privilege site account. The same contract applies to a local process, an external launcher and a smoke trial. An owner supplies isolation, runtime dependencies and any site permissions. Restrict a model's network and filesystem privileges according to the sensitivity of its data. A scratch directory alone provides no security boundary.

## Per-run filesystem

Bind one stable absolute execution directory to the service run UUID, or to the trial UUID for a smoke test. Use private permissions, exclusive creation and a single local supervisor for this identity. Reopen this directory on recovery. Keep service tokens, the supervisor's journal and transfer metadata outside the program-visible tree.

```text
RUN_DIR/
  inputs/                  files and directories from the input inventory
    parameters.json        effective values, including {}
  outputs/                 initially empty, written by the program
  work/                    scratch and working directory
  logs/stdout              append-only standard output
  logs/stderr              append-only standard error
  state/                   durable author hook state, private to this run
```

Stage into a private temporary directory. Validate the assignment, declared paths, required inputs and pinned release digest. Verify every downloaded file before exposing the tree. Flush and install the full tree atomically. Treat inputs and the release as read-only. Independent runs share only immutable release data. Do not clear any of these paths when reconnecting to an existing execution.

## Invocation

| Property | Contract |
| --- | --- |
| Direct execution | Invoke the absolute staged executable with exactly two arguments, absolute `RUN_DIR/inputs` and `RUN_DIR/outputs`, in that order. |
| Python | Invoke the verified interpreter with absolute staged script, then the same two arguments. A script can read them from `sys.argv[1:3]`. |
| Working directory | Absolute `RUN_DIR/work`, independent of the author project and the recipient's paths. |
| Channels | Close standard input to readers (immediate EOF). Capture standard output and standard error as separate byte streams. Drain both concurrently. |
| Environment | `TOOL_RUN_ID` is the canonical run or trial UUID, `TOOL_RUN_DIR` the absolute execution directory, `TOOL_MODEL_DIR` the absolute staged release root. Set `HOME` to the run directory and `PATH` to a trusted site search path. |
| Isolation | Start from an empty environment. Forward only explicitly approved runtime and site values. Close unrelated descriptors. Never inherit service credentials, invitation tokens, storage credentials, agent sockets or recipient-provided environment overrides. |

Use an argument vector without shell evaluation, including for filenames containing spaces. Executable scripts provide their own interpreter line. Inputs are files and data. A string supplied by the recipient cannot select an executable, hook path, working directory or scheduler flag.

### Python resolution

For `runtime.python`, use the absolute `ENUMERAY_SHARE_PYTHON` override if present, otherwise search the trusted execution-host path for `python<major>.<minor>`. Resolve the real executable, verify its full reported version via its own `sys.version_info` in isolated mode, and require the requested major and minor. Reject a missing, non-executable or mismatched override without fallback. A runtime declaration applies only to the entrypoint. Hooks must be independently executable.

Record the absolute executable path in private state and its [portable identity](publication.md#version-identity) in the release digest. Verify both before the trial and each launch. Missing or changed dependencies require author intervention. If the interpreter changed, the worker must restore the pinned interpreter or prepare a new version for future runs. Keep pending jobs bound to their original selection. Avoid writes into the release, for example by disabling Python bytecode cache generation.

## Local execution

Without `hooks` the entrypoint **is the job**. It must remain attached until its work ends. Supervise its process group, preserve exit evidence and capture both logs through EOF. Persist a unique launch intent under the run identity before crossing the process-creation boundary. A detached durable supervisor records the actual process identity, start evidence and terminal outcome, so disconnecting the sharing CLI need not stop accepted work. On restart reconnect by this identity, including host boot and process start identity. A PID alone can be reused. After restoring worker state, apply the [launch evidence rules](../behaviour/workers.md#recover-from-a-restored-worker-journal) before making any launch or cancellation decision.

* If the worker proves the program never started and an authorized assignment remains, it may continue the original launch. If it sees a live supervisor, reattach. If it has a durable terminal record, replay the outcome, logs and result. If evidence cannot establish what ran, report `unknown` and preserve state for reconciliation. Never repeat an uncertain launch.
* For a durable cancellation request, first check whether completion already won. Before launch, atomically prevent launch and confirm cancellation. For a live verified process group, request graceful termination, allow 10 seconds, recheck group identity and force termination of any remaining members. Confirm death and drain logs before recording cancellation. An interrupt of the sharing CLI closes admission independently.
* Zero exit records `succeeded`. An unexpected signal, nonzero exit or definitive launch error records `failed`. An observed stop caused by cancellation records `cancelled`. A natural exit that wins a cancellation race keeps its original outcome. A failed delivery, missing supervisor or revoked lease by itself proves no terminal outcome.

## External execution

Declaring `hooks.status` makes the entrypoint a **launcher**. It receives the
same two paths and environment. The author chooses the execution backend and
supplies the launcher and hooks. Backend commands, job handles and accounting
stay in the author wrapper and its private state. The worker and service use
the same execution contract for every backend.

Before contacting the backend, persist an exclusive, durable submission
intent under `state/`. Include a correlation key derived from the run UUID
and enough site evidence to distinguish recycled IDs. Persist any backend
receipt before returning. Limit the launcher to 120 seconds or the remaining
trial budget, whichever is shorter. Stop the launcher at its deadline and
reconcile using `status`. This deadline applies to submission.

A successful launcher exit acknowledges the attempt. A timeout, nonzero exit
or missing reply can still follow successful submission. Reconcile the original
intent through `status` after the launcher exits or becomes unreachable. If
the wrapper can prove that submission never started or was definitively
rejected, preserve that proof under the original intent and return `failed`
from `status`, including after restart. A local error proven to occur before
the submission command could start is sufficient evidence. If submission may
have taken place, a missing reply or empty backend lookup leaves the run
`unknown` until there is definitive evidence. When the wrapper or worker
state was restored, apply the same [launch evidence rules](../behaviour/workers.md#recover-from-a-restored-worker-journal).
Use the status hook to find evidence tied to the original run correlation.
Verify the execution identity before directing cancellation or fetch to it.

Run each hook from `work/` with **one** argument, the absolute `TOOL_RUN_DIR`, closed stdin, the same controlled environment and the same pinned release. Serialize hook calls for a run. Repeated calls must be safe. Hook diagnostics go to owner-only diagnostics. Reserve `status` stdout for its protocol. Bound each `status` and `cancel` call to 30 seconds and each `fetch` call to 120 seconds, subject to any shorter remaining trial deadline. Terminate an overrun hook, retaining all correlation records.

| Hook | Successful return | Failure or uncertainty |
| --- | --- | --- |
| `status` | Exit 0 and emit one UTF-8 JSON object with only the required `state` and optional `started_at` fields. Use one of the six states below. Include `started_at` as UTC RFC 3339 ending in `Z` when the original execution's actual start is reliably known. `{"state":"running"}` is valid for a state-only hook. | Malformed data, extra values, missing backend evidence, timeout or nonzero exit yields `unknown`. Retry observation with bounded backoff. |
| `cancel` | After a durable request, target the verified original job while it is queued or running. Exit 0 acknowledges delivery. Poll `status` until terminal. | A missing hook disables external cancellation once assigned. A lost reply or nonzero exit requires another observation. Retry delivery only for the same verified live job if still requested. |
| `fetch` | After confirmed termination, atomically materialize available results into `outputs/` and exit 0. Omission means results are already accessible. | Retry transient failures in the original workspace. Preserve the observed outcome and leave the result pending until reconciliation. For definitive partial availability, install only retained files and return 0 for normal inventory validation. |

`queued` means the backend accepted pending work. `running` means observed live execution. `unknown` means the wrapper cannot prove the current state. `succeeded`, `failed` and `cancelled` are immutable claims based on authoritative terminal evidence. Send hook observations to the service on a change or when the assignment needs fresh evidence or a budget expiry report. Progression from uncertainty to any evidenced state is possible. The cancellation hook cannot announce a terminal outcome. Any reported
`started_at` describes the original program execution. Preserve that time
on repeat and recovery. The [execution budget](../behaviour/runs.md#execution-budget)
uses this evidence or the first committed running observation.
Configure external programs to append to the two log files, or have the wrapper copy captured output with durable byte offsets. Never forward the status protocol into user logs.

### Requeued external jobs

Report `queued` after `running` when the status hook verifies that the
original submitted job is pending again under the same backend identity.
Verify it against the persisted correlation and evidence for the original
submission, including after worker restart. Use `unknown` when the original
job or its state cannot be verified. A returned job handle alone supplies
insufficient evidence.

Observe the queued job under the same assignment, release and workspace.
Preserve the original start evidence, logs, pending cancellation and any
recorded execution deadline. The backend decides when the job runs again.
Use the normal hook protocol to report its subsequent state. The worker
keeps one occupied slot and only observes or cancels the existing job
through the hooks. It never invokes the launcher again for a requeue.

### Slurm correlation

The [Slurm reference wrapper](../examples/slurm/author/slurm.py) implements the
generic hooks with a site-approved submission host, a shared execution tree,
one allocation per invocation and accessible accounting. It performs the
following operations in the author's project.

1. Persist the submitter UID, an earliest search time and `enumeray-<TOOL_RUN_ID>` before invoking `sbatch --parsable`. Direct both streams to the run logs and preserve the returned allocation ID and cluster.
2. If the OS proves `sbatch` could not start, retain the launch failure and report `failed` through `status`. When submission may have reached Slurm, query both live jobs and accounting for the original UID and exact name. Require one matching cluster and allocation, consistent with any receipt. Persist the handle. Absent, contradictory or ambiguous evidence means `unknown`. Never issue another scheduler submission to discover whether the first worked.
3. Recheck allocation identity, UID, name and current live state before cancellation. Target the verified cluster and job ID with ownership and name filters. If completion won, use its accounting result.
4. Distinguish scheduler wait from execution. Confirm the terminal allocation and applicable steps, time bounds, exit codes and absence of remaining live work. A successful report requires a completed allocation and successful recorded steps. A missing queue row alone proves nothing.

## Finalization

Persist the terminal observation first. Complete any fetch, capture remaining log bytes, close both streams and publish the verified [result inventory](inputs-outputs.md#inventory-and-finalization). These deliveries retry independently under the same assignment. A release must outlive the work it serves, including pending transfer recovery. Never rerun a program to reconstruct missing logs or results. A smoke trial uses the same workspace and lifecycle with a private [comparison and deadline](publication.md#smoke-trial).
