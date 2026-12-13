# User journeys

The working examples live in [examples](../examples/README.md). Commands in this document describe the target CLI. Each person uses a separate account and local directory. Replace uppercase arguments with the actual values. Sign in with `enumeray auth login` against the same service. First sign-in
creates the account after the issuer verifies the identity and address.
Lee can sign in as soon as the invitation arrives, then redeem it with the
ordinary submission or acceptance command. [Account protocol](../interfaces/api.md#self-service-account)

## Offer a private tool

1. The author runs the [meter program](../examples/meter-readings/author/publication.json) locally and confirms the fixture. They install any dependencies and give the worker a dedicated, writable state location.
2. In `meter-readings/author/`, run `enumeray share . --with lee@example.org`. Enumeray stages only declared files, tests the candidate, activates it and prints a reference and private invitation path. Keep the process running.
3. Send Lee the reference and the invitation file through a private channel. The file is a secret. Granted recipients can see the publisher's verified email. If creation fails after activation, use `enumeray access invite SHARE lee@example.org` in another terminal. Inspect the active version before retrying.
4. An unrelated account trying the reference or file receives no interface or run access. The owner can inspect `enumeray access list SHARE` and revoke a pending or accepted invitation with `enumeray access revoke SHARE lee@example.org`.

## Run with existing inputs

Lee has `inputs/readings.csv` and `inputs/parameters.json` in the [recipient directory](../examples/meter-readings/recipient/inputs/parameters.json). With the invitation stored outside the input tree, Lee runs

```sh
enumeray submit SHARE --invite-file PATH --wait
```

The CLI redeems the invitation, reads the active description and freezes the validated inputs. Before sending them, it reports the publisher's verified email and explains that the inputs go through the service to the publisher's worker. After collection, read the reported run directory. At `max_kwh = 120` the report has header `meter_id,kwh` and exactly one data row, `M-02,143`. Compare with the [expected file](../examples/meter-readings/expected/exceptions.csv). Lee can remove the invitation file after successful redemption. `enumeray submit --wait` creates a second run using the saved share.

If the share is closed to new runs, `submit` reports it before copying or
uploading Lee's inputs. Lee can try again once it is accepting runs. If the
share closes during the upload and admission returns `share_offline`, Lee
can use `enumeray submit --resume RUN` with the printed local reference when
the share reopens.

A script that needs the full report can use `enumeray submit --wait --require-success`.
It can use exit 0 to proceed after successful execution, complete results and
verified collection. If the run failed, the CLI saves the available files and
reports the run directory with exit 1.

## Start with an empty workspace

Lee has meter IDs and readings in kWh. After redeeming the invitation, Lee scaffolds a workspace.

```sh
enumeray access accept --invite-file PATH
enumeray init SHARE experiment
```

The initialization report shows the meter project's description, a two-reading
CSV example, the submit command and the expected report. Use the example's
header and units to fill `experiment/inputs/readings.csv` with your own readings.
For readings of 82, 143 and 110 kWh from M-01, M-02 and M-03 respectively, the
default threshold of 100 selects M-02 and M-03. Repeating `init` preserves
Lee's edits. To use a threshold of 120 kWh for one run, submit with an override.

```sh
enumeray -C experiment submit --set max_kwh=120 --wait
```

Open the collected `exceptions.csv` in the printed run directory. The report
has header `meter_id,kwh` and only one data row, `M-02,143`.

## Find a share again

Lee accepted the meter invitation earlier. On a new machine Lee signs in
to the same service and lists the accessible shares.

```sh
enumeray auth login
enumeray shares
```

Find `Meter readings` by name and verified publisher email, then copy its
listed reference in place of `SHARE`.

```sh
enumeray init SHARE experiment
```

An offline share still has its published interface. Lee can initialize
the workspace and submit once the worker is online.

## Check a prepared workspace

Lee has accepted the invitation and wants to check the meter inputs before
the author reopens the share.

```sh
enumeray -C experiment submit --validate-only --set max_kwh=120
```

If `inputs/readings.csv` is missing, the CLI identifies it. Once the files
and parameters pass, the CLI reports the checked version, availability
and `max_kwh = 120 (--set)`. If an earlier `init` saved `100` and the
publisher's current default is `150`, a check without `--set` still reports
`max_kwh = 100 (parameters.json)`. Lee can review that value, then submit
with the intended inputs and the checked version ID via `--expect-version`.

## Share a solver with one licence

The author starts the worker in the solver project.

```sh
enumeray share . --max-parallel 1
```

Two invited colleagues can submit to the share. The worker claims the earlier run and leaves the other queued until the first execution is confirmed finished. If the solver uses Slurm, waiting in Slurm's queue already occupies the slot. The worker keeps the saved limit when the author restarts with `enumeray share .`.

## Limit a share's waiting queue

The author of a solver with one licence starts it with one job slot and
ten waiting places.

```sh
enumeray share . --max-parallel 1 --max-queued 10
```

With one run claimed and ten accepted runs waiting, a new submission
reports a full queue. The recipient can retry the prepared run later with
`enumeray submit --resume RUN`. Once a worker claims one of the waiting
runs or its submitter cancels it, the service can admit another run.
An ordinary restart keeps the limit. To remove it, restart with
`--max-queued unlimited`.

## Cap input size for a share

The author of a CSV checker sets a 50 MiB total input file limit per run.

```sh
enumeray share . --max-input-bytes 52428800
```

A recipient sees the limit in `describe`. If the selected files exceed it,
`submit` reports the total and limit before uploading. The service checks
its current limit when accepting each run. An ordinary restart keeps the
cap. Restart with `--max-input-bytes default` to use the service ceiling.

## Finish queued work before maintenance

The author opts in when starting the worker.

```sh
enumeray share . --drain-on-stop
```

With a run in progress and two more already accepted, press Ctrl+C once.
The share closes to new submissions. The worker finishes the three runs and
delivers their logs and available files to the service before exiting. The
recipients can collect after the author has gone offline. Press Ctrl+C again
to detach immediately and leave any remaining work for the next start.

## Follow two long jobs

```sh
enumeray submit --name baseline
enumeray submit --name comparison --set max_kwh=120
enumeray status
enumeray logs baseline --follow
enumeray cancel comparison --wait
enumeray status comparison --outputs
enumeray collect comparison --wait
enumeray collect baseline --output baseline-export --wait
```

Use a job with the corresponding parameter. Stop following with Ctrl+C to issue another command. Cancellation can race with completion. Inspect the actual outcome and result completeness. `status comparison --outputs` shows the available paths and file sizes before collection. It reports pending if the result inventory is still being prepared after execution ends. Each run keeps its own inputs and outputs. A bare `collect` now requires a target.

## Limit a script's wait for collection

```sh
enumeray --json submit --name batch --wait --wait-timeout 10m
```

The ten minutes start when the CLI saves the receipt. If collection is still
pending at the deadline, the script gets exit 3 and a `pending` record with
the accepted run's local reference. The job continues. The script can later
run `enumeray collect batch --wait` to collect that run and reuse any verified
downloads.

## Set a budget for a run

The author of a cancellable workflow puts `"execution_budget_seconds": 7200`
in `publication.json` before publishing. Recipients can see the two-hour
budget in `describe`. Once a run starts, `status` shows its deadline when
recorded. If the run reaches it, the worker requests cancellation.
`status` reports the request and follows the actual outcome. Any
available result files follow the ordinary collection rules.

## Chain two shared programs

Lee has access to a meter check and a file digest tool shared by separate
publishers. Run the meter check with `--wait --require-success` and use the
verified `exceptions.csv` as the digest tool's `payload.txt`. The second
submission sends those CSV bytes to the second publisher. A failed
upstream run leaves its available files for inspection and stops the script
before the second submission. [Worked example](../examples/README.md#chain-a-meter-report-into-a-second-share)

## Collect one output file

With access to the share and prepared inputs for the
[directory example](../examples/README.md#empty-directories-and-export),
submit a run, inspect its manifest and collect a single digest.

```sh
enumeray submit SHARE --name tree
enumeray status tree --outputs
enumeray collect tree --file digests/nested/top.txt --wait
```

The digest is verified in the usual run output directory. With other files
still on the service, the local collection is partial. `enumeray collect tree`
can fetch the remaining files and verify the full inventory. Use the deadline
shown by `status tree --outputs` to decide when to collect the rest. The
deadline appears after the service has recorded termination, finalized the
outputs and closed the logs, or after automatic recovery closure.

## Recover a disruption

* If acceptance is uncertain, use the local ID printed by `status` with `enumeray submit --resume RUN --wait`. Changes to editable files belong to future submissions. Never create a fresh submission just to observe an earlier one.
* If only the download stopped, use `enumeray collect RUN --wait`. An existing file with different bytes must be moved aside by its owner before collection can finish.
* If the author stops sharing, new submissions fail once admission closes. Restart `enumeray share .` with the same project and worker state. Reconcile assigned work before admitting more. An uncertain launch can leave a run unknown while the worker looks for reliable execution evidence.

## See when recovery ends

The worker for Lee's run disappears and the service reports `unknown`.
`enumeray status RUN` shows how long the service will wait for new
execution evidence or delivery progress. If the run's configurable
recovery window elapses, status shows closed recovery alongside the
last evidenced execution state. Lee can retrieve any finalized files
and committed logs through the recorded download deadline.
[Run retention](../behaviour/retention.md)

## Wait for a worker to return

Lee's run was accepted just before the worker went offline. Nobody claimed
it. `enumeray runs` shows it queued with a deadline for the worker to return.
With a two-day recovery window, the same run can start when the author
returns after overnight maintenance. If the worker stays unavailable
through the deadline, `runs` reports that the run was cancelled before
launch and shows how long its record will be retained.
[Unclaimed run recovery](../behaviour/retention.md#unclaimed-runs-during-worker-outages)

## Recover results on another machine

Lee loses the original workspace and signs in to the same service on a new
machine. From an empty directory, run

```sh
enumeray auth login
enumeray runs
```

Find the intended run by the share name and submission time. Use its listed
ID to see the retained paths, sizes and download deadline.

```sh
enumeray status --run-id RUN_ID --outputs
```

Download the meter report on its own, then use the same destination if
you want a full verified result and its record.

```sh
enumeray collect --run-id RUN_ID --output meter-results --file exceptions.csv
enumeray collect --run-id RUN_ID --output meter-results
```

The second command verifies and reuses the downloaded file. Read
`meter-results/outputs/exceptions.csv` and the `result.json` saved by the
full collection.
The record includes the publisher's account ID and verified email as
recorded when the service accepted the run. It also includes the description
from the version pinned at acceptance and the actual parameters and input
fingerprints. The saved description tells Lee that the original default
was 100 kWh. The record's `parameters.max_kwh` is 120 because that is the
value Lee used. Lee can compare a local copy of `readings.csv` with its
saved byte count and SHA-256. If the output is pending, add `--wait`. If
the share is offline or Lee's grant has been revoked, the accepted run stays
accessible to Lee through its retention period.

### Inspect or stop an active run from another machine

If `runs` shows that another run is still active, use its listed ID to
follow the retained logs and new entries.

```sh
enumeray logs --run-id RUN_ID --follow
```

If Lee decides to stop that run, use the same ID from another terminal.
The command waits for the actual terminal outcome, including normal
completion if it wins the race with cancellation.

```sh
enumeray cancel --run-id RUN_ID --wait
```

## Upgrade without disturbing existing work

The author edits `run.py`, stops the foreground worker, and runs
`enumeray share .` again from the same project on the same host. Keep the
project binding and private worker storage. The old release contains its
own staged copy of `run.py`.

The share is closed to new runs during restart and recovery. Once the saved
release and runtime are ready, the same share accepts work on the old version
while the worker tests the edited program. A failed trial leaves the old
version serving. After activation, new submissions use the new version.
Previously accepted runs, including jobs still queued, use their original
release. If the old runtime is missing, the author can stage and test the
replacement while the share is closed. After successful activation, the same
share opens on the replacement. An unclaimed run pinned to the old version
waits until its recovery deadline. Restoring the old runtime and staged
release in time lets that run proceed while the replacement serves new work.

After the queued jobs have finished and their results and logs have
settled, the worker can remove its staged copy of the superseded release.
If the author later reactivates that version, the worker stages and
verifies the matching files again.

If another publication commits during the update, the service rejects the
outdated activation, including after a rollback to the same version. Review
the current version before starting the update again.

A recipient can inspect the active version and require that version for a fresh run.

```sh
enumeray describe SHARE
enumeray submit SHARE --expect-version VERSION_ID --wait
```

Use the `version_id` from the description. If the CLI reports a version mismatch,
inspect the current description. To run the new version, use its ID in
a fresh submission from the same workspace. Edit inputs that no longer fit,
including any values written to `parameters.json` by an earlier `init`. Running
`init` again can add missing templates and preserves existing files.

## Recover a run after restoring worker state

An author restores a disk snapshot taken after an assignment was received
and before its program launched. The program later started, so the restored
journal's missing launch entry leaves the outcome uncertain. The author
recovers a surviving execution record for the same assignment and the worker
resumes observation. If the evidence is inconclusive, the recipient sees
`unknown` and the assignment stays bound to its original run.
[Recovery procedure](../behaviour/recovery.md#operator-reconciliation)

## Operate a site

An operator provisions HTTPS, identity, durable metadata and private object storage. The site author obtains permission to run on a submission host, checks shared paths and scheduler accounting, and uses the [Slurm example](../examples/slurm/author/publication.json). The recipient uses the same workspace and commands. If accounting disappears, the operator correlates the persisted intent with actual scheduler records and restores visibility. Only confirmed evidence can close a run. Keep its state when evidence is inconclusive.
