# File handling and verified transfers

A transfer is an internal step of submission, execution or collection. Both sides use the same inventory, verification and conflict rules. [Paths and entries](../interfaces/inputs-outputs.md#paths) define the filesystem grammar. [HTTP transfer protocol](../interfaces/api.md#transfer-protocol) defines framing, authorization, part limits and range responses.

## Freeze before sending

1. Open a trusted source root with no-follow traversal. Reject a root overlapping the destination, other run directories or control state. Enumerate all entries including hidden names, explicit directory records and zero-byte files. Verify declared slots, parent consistency, path portability, uniqueness and limits. Never walk into links, mounts, special files, credential directories or siblings outside selected roots.
2. Open each regular file by handle. Stream into private temporary storage, counting bytes and computing SHA-256. Compare source device, inode, size and modification/change metadata before and after each read, and check membership and identity again at the end of traversal. Fail on detected changes. The consistency guarantee is the installed snapshot. An author needing a transactionally consistent multi-file source must quiesce its writers or supply a filesystem snapshot.
3. Save effective canonical parameters and a sorted inventory. A directory has no blob or checksum. A zero-byte file has the SHA-256 of empty bytes. Preserve exact file contents, including line endings, binary zeros and trailing whitespace. Ownership, timestamps, extended attributes and executable permissions never transfer with user data.
4. Flush files and directories and publish the frozen bundle atomically with the retry key. Mutable hard links back to input files are forbidden. A copy-on-write clone is allowed only with proven independent bytes. An interrupted pre-freeze attempt has uploaded nothing. Revalidate frozen bytes on recovery. Report tampering and preserve evidence.
5. The first possible upload starts here. Read only the installed tree for this identity. The next edit to the source belongs to a later submission. Persist the complete request with verified blob references before its first POST. [Record format](../interfaces/workspace.md#durable-record)

## Upload and attach

| Checkpoint | Private journal and recovery rule |
| --- | --- |
| Reserve | Record purpose, principal, share/version or assignment, relative name, size, whole digest and reservation key before the request. Replay that key after a lost response. Persist upload and blob IDs on receipt. |
| Parts | Record part number, offset, length, digest and acknowledgement. Stream with bounded buffers. Parallel writes may arrive out of order. Inspect the authoritative part list after interruption and reuse only exact verified matches. |
| Seal | Submit completion after the exact part set exists. A timeout may leave verification in progress. Inspect state and wait. Treat an object store multipart ETag as opaque. Verify the whole byte stream independently. |
| Attach | Only a verified, unexpired object in the same authorization context may appear in an accepted request or finalized result. Attach the inventory atomically. An upload success alone grants no read capability. |
| Expiry | Reconcile a possible acceptance or result commit first. Otherwise restore a required expired blob ID using identical frozen bytes, length, purpose, principal and digest. A new upload key never implies a new run key. |

### Limit checks

1. The recipient CLI checks the complete input inventory. The worker checks
   the complete output inventory it intends to publish after
   [applying the aggregate limits](#apply-aggregate-output-limits). Check the length of
   each file, the entry count and the total file length before the first upload
   reservation for that inventory. Bound local snapshot storage while reading
   the entries.
2. When reserving an upload, the service checks the declared length of that
   file and accounts for it against the configured storage quota before
   allocating storage. Count reserved and retained bytes against the site
   budget. Concurrent submissions to the same share version can hold their
   own input reservations.
3. At run admission and result finalization, the service checks the per-file
   bound, entry count and total file length against the complete proposed
   inventory before committing any attachments. Apply the per-run caps to
   the inventory for that run and direction.

Count directory records as entries. Sum file lengths with checked arithmetic
and count the bytes at each path, including equal content at different paths.
Cap in-flight part buffers and open handles. A limit error preserves the
previous accepted state and identifies the exceeded limit without disclosing
other users' usage. See the [transfer protocol](../interfaces/api.md#transfer-protocol)
for the caps and failure response.

### Input byte limit

The share's effective total input file limit is `Description.max_input_bytes`.
It defaults to 1 TiB. The author can set a lower cap with
[`share --max-input-bytes`](../interfaces/cli.md#share). Count file bytes at each
input path. Directories and the separately bounded parameter object supply no
file bytes. A zero-byte cap admits inventories containing only zero-byte
files and directories, subject to the normal declarations and entry limit.

For fresh `submit` and `submit --validate-only`, preflight the complete safely
enumerated inventory using the described cap. Bound copying and recheck
the frozen byte total for submission before reserving uploads. Exceeding
the cap locally exits 2 with non-retryable `limit_exceeded`, the total bytes
found and the allowed bytes. A local rejection creates no new upload
reservation or accepted run.

On resume, resolve any uncertain acceptance before checking the cap. If
additional uploading is necessary, read a fresh authorized description
and apply the cap to the frozen inventory before sending more bytes.
Preserve the local reference, frozen files and original key on refusal.

For fresh acceptance, the service sums lengths from the verified input
inventory and compares the total with the current share cap under the
admission lock. An oversized request receives `413 limit_exceeded` with
`retryable: false`, the submitted total and the allowed bytes. Commit no
attachments or run. Prepared input reservations keep their normal lifetimes.

## Worker staging and publication

Verify the entire assigned input tree and recreate effective `parameters.json` before making the workspace visible. Create directories in parent-first order. Stage downloads and journals outside the data roots. No hidden control files may appear in program inputs or exports.

After confirmed termination and any fetch, take a stable private snapshot of eligible outputs. Keep safe, independent declared entries even after failure or cancellation. Preserve explicit empty directories, including nested ones. An unreadable, unsafe or missing required entry makes the set incomplete. Report the affected path to the owner. Never include a path outside the declarations. Temporary storage or network failure leaves finalization pending while the retained bytes are retried. Commit one immutable manifest, with empty `entries` when appropriate.

Check each declared regular output file's length from its safely opened
handle before copying it into the snapshot. If it exceeds the per-file
transfer cap, omit the entire file before reserving an upload for it. Report
the relative path, observed length and per-file cap to the owner. Verify and
finalize the remaining eligible inventory under the normal transfer limits.
Apply the [completeness rules](../interfaces/inputs-outputs.md#inventory-and-finalization)
to the omitted file.

### Apply aggregate output limits

At acceptance the service records the share's effective output file byte
limit in `Run.max_output_bytes`. It defaults to 1 TiB and the author can
set a lower cap with [`share --max-output-bytes`](../interfaces/cli.md#share).
Use the limit in the assignment's run when selecting outputs, including
after recovery. Count file bytes at each retained path. A zero-byte cap
allows directories and zero-byte files within the entry count limit. The
log capture limit applies separately.

After applying the safe path, declaration and per-file rules, consider
eligible entries from required output slots first, including descendants
of required directory slots. Then consider eligible entries from optional
slots. Within each group, use ascending unsigned UTF-8 bytes of the relative
path. This visits a directory before its descendants.

A candidate can be retained only when it is a top-level output or its
parent is retained. Include it only if it fits both the entry count
limit and the run's recorded output byte limit. Check the remaining
allowances before copying file bytes. Continue scanning so a later entry
can still fit. Apply the normal safe staging and verification rules to each
candidate that fits. Charge one entry for each included directory or
file and count the full file length at each retained file path. Use the
usual inventory path order when serializing the manifest.

Freeze the selection and record omitted relative paths and the limiting
reason in the worker's private output journal before reserving uploads.
Use the same frozen inventory and bytes when retrying delivery. Temporary
storage or upload failures follow the ordinary pending and retry rules.

If an aggregate cap causes omissions, finalize the verified selection with
`complete: false`. When the snapshot is recorded, report a warning in the
author's `share` diagnostics with the run ID, the limits reached, the
eligible and retained entry counts and byte totals, and the omitted entry
count. For a byte-limit omission report the run's recorded limit in bytes.
Include the location of the private diagnostics listing the omitted paths
and reasons. The service sums verified file lengths in the proposed
manifest and checks the same recorded limit before attaching any output.
An oversized manifest returns `413 limit_exceeded` with `retryable: false`,
the proposed total and the recorded limit. The assignment can retry
finalization with a conforming manifest. A finalized manifest follows
the usual immutable replay rules.

## Download, collect and export

1. Validate the entire manifest before touching user paths. Reject links and duplicate, case-folding or file/directory conflicts in both the manifest and destination. Preflight existing output files by size and **whole SHA-256**. Accept exact matches and report other existing output files as conflicts. Validate an existing [export record](#retry-a-workspace-export) separately. Preserve unrelated paths. No persistent progress markers inside returned directories.
2. Journal the expected digest, size, blob ID, target root identity, temporary file identity and durable verified byte ranges outside user data. Use a user-private temporary file on the destination filesystem. Sync bytes before advancing the journal. Keep a digest for every checkpointed range. After a crash rehash saved ranges, discard untrusted ranges and request only missing bytes. A malformed range, changed digest or unexpected full reply cannot be appended to a prefix.
3. Require the exact full size and SHA-256 for each output file, including for an existing file or resumed transfer. On mismatch quarantine or discard temporary bytes, report an integrity error and leave visible data untouched. Recheck destination parents by open handle and install atomically without replacement. If another writer installed the output file first, accept only an independently reverified identical file. Sync the parent directory.
4. For a full collection, recreate every directory entry and verify the resulting expected tree. A partial failure preserves already verified files and the outstanding journal. Mark the canonical record verified only after every entry is materialized. `--output` selects a distinct, non-overlapping root. Export from the verified bundle and [install the run record last](#retry-a-workspace-export). An export failure does not invalidate canonical data.
5. Serialize concurrent collectors per run and destination. Advisory locks supplement exclusive file installation. A repeated collection rehashes existing files and never launches work. A conflicting local edit must be moved aside by its owner. No collection or export deletes remote bytes.

### Retry a workspace export

Under the run and destination locks, preflight the destination's
`run.json` and every retained output path against the verified canonical
bundle before writing to the destination. For an existing record, apply
the [export record checks](../interfaces/workspace.md#exported-run-records).
Reject an invalid or conflicting record with the normal file conflict.

Reuse and reverify matching output files. Fill missing entries from the
verified bundle under the usual no-replacement rules. Preserve a matching
existing `run.json` as a point-in-time record and report success only after
verifying the complete output tree. For a new export, install the record
atomically after verifying the output tree. If another writer installs a
record first, apply the same record and output checks to that destination.

### Recover a result by service run ID

Start from an authorized run observation with a terminal outcome and finalized
manifest. Use the same safe traversal, range verification and durable
installation rules as [download and collect](#download-collect-and-export).
Authenticate each blob request through the selected run's output inventory.

Accept an absent or empty destination, or one with a matching private journal
or [result record](../interfaces/workspace.md#recovered-results). Validate
the whole manifest and any existing journal or record before writing. Reject
a mismatched origin, account, run identity or finalized inventory. Under the
destination lock, preflight the expected output paths for the requested
collection. Reject conflicts and preserve existing bytes.

Use the same recovery directory and journal for a selected file and a full
collection. For a selected file, preflight, verify and install the file and
its required parent directories only. Reverify matching files and saved
ranges and request only missing bytes. Keep the matching journal after
selected-file success so a later full collection can use the same destination.

For a full collection, read the [accepted input metadata](../interfaces/api.md#accepted-input-metadata)
after observing a terminal outcome and finalized result. Before any blob
request or output write, validate the response and require its run and version
IDs to match the run observation. Treat input paths as data for the result
record. If the read fails or the response is invalid, report the error and
preserve existing files and resumable state.

Under the destination lock, compare an existing result record's parameters
and input entries with the authorized metadata using canonical JSON. A
mismatch is a file conflict. Reverify the entire retained output tree before
reporting success. Write the record, including the accepted input metadata,
last with an atomic no-replacement install. Preserve an existing matching
record as a point-in-time snapshot. Keep the journal until the full result
record is durable.

### Selective collection

For a workspace-local run, validate the whole finalized manifest, then
preflight the destination for the selected regular file and its parents.
Download just that file and materialize the directories needed to place it
at its manifest path in the canonical output tree. Use the same run lock, private transfer
journal, byte verification and no-replacement rules as for a full collection.
Continue an interrupted transfer from the verified ranges for that entry.
A full collection can reuse those ranges or an already verified local file.
Keep the complete manifest in the run observation and apply the
[collection state rules](../interfaces/workspace.md#durable-record).

## Boundary cases

Test sizes 0, 1, one part minus one byte, exactly one part, one part plus one byte, the maximum representable file and the next byte. Use synthetic metadata for upper limits. Exercise actual multi-part streaming near the first boundary, truncated and corrupted ranges, duplicate writes, delayed object visibility, an interrupted final rename and a directory whose only descendants are empty. [Acceptance suite](../verification/acceptance.md)
