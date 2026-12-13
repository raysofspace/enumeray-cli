# Workspace contract

All paths below are relative to the stated root. Tool-owned directories are user-private (0700), records and secret files 0600. Create with restrictive permissions from the start. Reject links and special files at every traversed component. Readers reject duplicate JSON keys, future schema versions and inconsistencies between recorded identity and location. A path from a receipt never selects a destination.

## Author project

```text
meter-readings/author/
  publication.json
  run.py
  examples/smoke/
    inputs/{parameters.json,readings.csv}
    expected/exceptions.csv
  .enumeray/
    project.json
    invitations/<random-uuid>.json
```

The author supplies the [manifest](publication.md), program and any declared fixture. `project.json` contains `schema_version: 1` and non-secret `service, owner_id, share, worker_id`. Commit this binding locally before reserving the share. Keep `.enumeray/` out of version control and all source snapshots. A project copied without its binding starts a new share. A copied binding without matching private worker state fails closed. Move the project with its binding on the original host to retain identity. A recipient file is never part of a release.

The private [state base](configuration.md) holds `workers/<worker_id>/` with an exclusive host lock, matching binding, lease and activation journal, `releases/<digest>/`, `trials/<trial_id>/` and `runs/<run_id>/`. Execution roots must be on the filesystem visible to any external job. The site's state base may select such a filesystem. Keep service credentials in the secure store and outside every execution tree. See the [execution layout](execution.md).

Private worker state also records the saved `max_parallel` count for the bound share. Write the count atomically under the worker lock. See [parallel job limit](../behaviour/workers.md#parallel-job-limit) for recovery and defaults.

The service saves the share's waiting-run limit and both file byte limits.
Persist the exact lease acquisition request in the existing lease journal
before sending it. Include the lease ID and any supplied limit settings.
See [lease configuration](api.md#configure-input-and-output-byte-limits).

## Recipient workspace

```text
experiment/
  inputs/
    parameters.json
    readings.csv
  .enumeray/
    workspace.json
    transfers/r7k2/             # journals, locks and verified ranges
  runs/
    2026-11-25T143205.123Z_r7k2/
      inputs/
        parameters.json
        readings.csv
      run.json
      outputs/
        exceptions.csv
```

`workspace.json` is a closed object with `schema_version: 1`, `service` (origin), `user_id` (UUID), `share` (default). The first successful binding wins under an exclusive lock. Later explicit shares affect only their run. `init` refuses a different binding. The CLI works from the selected root, without searching ancestors. Keep tool state, fixtures and downloads outside editable inputs.

## Identity

Use fixed-width UTC creation time `YYYY-MM-DDTHHMMSS.mmmZ` followed by `_` and a random local ID matching `r[a-z0-9]{3,15}`. Generate at least eight random suffix characters for new IDs. Shorter examples are valid. Sort by directory name. The suffix resolves equal timestamps without asserting sub-millisecond order. Clock changes do not rename a directory.

A user alias matches `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. Preserve spelling and compare by ASCII lowercase. Local IDs and aliases share one namespace. Under an exclusive workspace lock, reconcile surviving records and reservations, reject alias collisions, retry random ID collisions and exclusively create the directory. Publish it atomically only once the snapshot is complete. Serialize each run's local writers independently. Two concurrent submissions can upload in parallel.

## Durable record

[run.schema.json](schemas/run.schema.json) defines the format. Resolve its references against the adjacent [OpenAPI document](openapi.yaml), loaded as YAML. [An example record](../verification/meter-run.json) illustrates the collected meter report.

| Phase | Durable facts before advancing |
| --- | --- |
| `frozen` | Local identity, service, account, share, version, effective parameters, SHA-256 inventory of copied files and empty directories, creation time, original retry key. |
| `prepared` | Every input blob verified. `request` holds the exact Submission. Serialize as RFC 8785 canonical UTF-8 bytes for every attempt. Once prepared it is immutable. |
| `accepted` | Original Receipt committed. Store the latest Run observation separately when available. Further local collection state never changes this phase. |

The snapshot's file inventory excludes `parameters.json`. Its bytes are the canonical effective `parameters` object. Dropping blob IDs from the request entries must reproduce the snapshot inventory exactly. Share, version and parameters must agree throughout. Receipt and observation must agree on run ID and acceptance time. Reject inconsistent state before sending anything. Keep service times in their original RFC 3339 representation.

`collection` progresses from `absent` through `partial` to `verified`. Only mark verified after installing and hashing the entire finalized inventory. An empty inventory can be verified. A verified collection can contain an incomplete result. A later integrity failure marks the collection partial until repaired.
Keep the final inventory in `observation.result`, the accepted publisher
identity in `observation.publisher` and the pinned publication text in
`observation.description`. Never infer verified status from a pre-existing directory.

After successful single-file collection, record `partial` unless the bundle
was already verified and the selected local file still matches. If the
selected file is missing or has changed in a verified bundle, mark the
collection partial. A full collection rechecks the entire inventory before
promoting `collection` to `verified`.

Write each update to a restricted sibling temporary file, flush and sync it, atomically rename and sync its parent. Rebuild the index from visible records. Incomplete staging directories can be quarantined before any network transfer. Missing transfer cache can be reconstructed by inspecting known reservations or rehashing local files. Losing `run.json` after possible acceptance is an identity failure. Report the damaged path, preserve evidence and recover the record from backup before retrying the submission.

### Exported run records

Export the verified tree as `DIR/outputs/` with a point-in-time copy of the
canonical record at `DIR/run.json`. The record includes submitted parameters,
file names, the accepted publisher identity and the pinned publication
description. Protect it as user data. Keep credentials, journals and
editable inputs outside the export.

Accept an existing export record only if it passes the normal schema and
consistency checks with an accepted receipt and verified collection.
Compare its parsed fields with the canonical record. Require equal
canonical JSON for all fields other than `observation`, including service,
account, local identity, receipt and frozen input record. Require the same
non-null finalized `observation.result`, including completeness and entries.

Compare the observations with the [revision rules](#merge-run-observations)
as a compatibility check. At equal revisions their canonical JSON must
match. At different revisions the newer one must preserve the older one's
fixed facts. A valid snapshot may precede log closure and the recorded
expiry. Use the existing snapshot for the export after [verifying its
files](../behaviour/transfers.md#retry-a-workspace-export).

### Merge run observations

Validate the `Run` schema and match its identity to the local receipt
under the configured service and account. Perform service reads outside
the run lock. Before applying the observation, lock the run and reread
its saved record. Compare [service revisions](../behaviour/runs.md#observation-order)
when the record has a saved observation.

* Use the first valid observation when the record has none.
* For a lower revision, keep and use the newer saved observation.
* At the same revision, treat identical canonical JSON as a repeat. Treat
  differing content as a revision conflict.
* For a higher revision, store the complete observation. It may skip
  revisions and can resolve `unknown` to `running` or report an
  external job as `queued` again. It must preserve fixed identity, the publisher and output limit recorded at acceptance, the
  pinned description, the configured execution budget and any recorded
  deadline or budget request time, any confirmed terminal state, known start
  and finish times, closed logs, a finalized result, closed recovery and a
  recorded expiry.

On a revision conflict, including an attempt to regress a fixed fact,
preserve the saved observation and collected files. Report the local error
`revision_conflict` with exit 1 and `retryable: false`. Update collection
state only under the normal local verification rules.

## Recovered results

Collection by service run ID installs files under `outputs/` in a results
directory. Full collection also publishes `result.json`.
[The result record schema](schemas/recovered-result.schema.json)
binds the recovered files to the service, signed-in submitter and
point-in-time terminal observation, including `observation.publisher`
from acceptance and `observation.description` from the pinned version.
Store the service's [accepted input metadata](api.md#accepted-input-metadata)
as `parameters` and `inputs`, using the same shape as the workspace run
record. These fields contain the effective values and the input directory
entries and file fingerprints. Use `{}` and `[]` for an empty parameter
object and input inventory. Protect the record as user data. Publish it
after verifying every retained output entry. A recovered result is
independent of the original workspace and its frozen inputs.

Keep the recovery journal under the client's protected
[local state base](configuration.md), keyed by the normalized absolute
destination. Serialize writers with the destination lock. Before writing
outputs, durably bind the journal to the origin, account, run ID, destination
identity and finalized inventory. Preserve checkpointed ranges and installed
files across interruption. A selected-file collection can use the same
journal as a full collection. Keep the binding until a full collection has
a durable record. The journal stays outside the results directory.
