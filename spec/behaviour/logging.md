# Logs and progress

The supervisor drains stdout and stderr independently, preserving every raw byte and the order within each stream. Across streams the order is the supervisor's observation order. Flush available fragments without waiting for a newline. Preserve binary data, incomplete UTF-8 and final unterminated lines. External wrappers append the job's streams to the same run-local capture. Hook control responses and private diagnostics stay outside recipient logs.

Use the [wire limits, offset, closure and truncation rules](../interfaces/api.md#logs-and-pagination). Persist the global record index, source stream and durable byte boundary before sending. On restart compare service `next_offset` with the local spool. Replay exactly the original records from the missing offset and reject changed history. Continue draining beyond the capture limit to avoid blocking the program. Report the explicit truncation offset even when filtering stdout only. Treat exhausted local storage as a capture failure requiring reconciliation. Never certify a gap as a clean close.

A finite reader drains through the bounded snapshot. A follower drains that history, then polls from its cursor through stream closure or the [end of recovery](retention.md#automatic-recovery-closure). A blank page can mean a timeout or a filter with no matching records. Flush records before advancing the cursor. On a network interruption use the last consumed page and suppress offsets already emitted during this invocation. Filtering can legitimately skip global offsets. Do not mix cursors between streams or users. A **new** invocation starts at retained history. A crash between terminal output and a local checkpoint may display bytes again. No exactly-once terminal display guarantee is assumed.

Execution status is independent of text in a log. `status --watch` reports changes in the Run observation. A printed “done” message cannot signal success. End the watch on confirmed termination or recovery closure. End following when the service reports that the available log history is closed and drained. A run cancelled before assignment has an immediately closed empty log.

Treat program output as untrusted bytes. Never parse log text into execution
decisions. Explicitly logged program data is visible to the submitter. Keep
site diagnostics and worker credentials out of the captured descriptors.

## Rendering and bounded JSON

Choose rendering separately for each destination descriptor. Write exact
log bytes to redirected output. On terminal destinations, render controls
visibly in logs and untrusted human-readable text, including published
descriptions and service messages. Preserve line feeds and tabs. Escape
the other C0 and C1 characters, DEL and Unicode bidirectional controls.
Display each invalid UTF-8 byte as `\xNN`. Process UTF-8 across record
boundaries within the same stream. JSON represents log records as base64
with their original stream identity.

For finite `logs --json`, serialize pages incrementally into a user-private
temporary file on local storage. Open it exclusively and unlink it before
writing. Buffer at most one page in memory. Emit the complete result and
its LF only after the snapshot is fully serialized. Cap the spool at
1 GiB of serialized bytes, including framing. If the result would exceed
that budget, emit one `log_output_too_large` error, `retryable: false`,
and exit 1. Suggest `logs --follow --json` with the same run and stream
selection, which streams JSON Lines and ends after retained history closes.
Disk or transport failure before output uses the ordinary single-error
contract. Close temporary storage on completion, failure or interruption.
