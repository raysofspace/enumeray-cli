# Retention and deletion

Retention is measured by server UTC time. User-visible expiry ends access atomically. Physical cleanup runs asynchronously, can be retried safely and must recheck references under lock before deleting bytes. A failed cleanup stays queued. An inaccessible storage backend is never evidence that a referenced file has been deleted.

| Data | Eligibility for removal |
| --- | --- |
| Open upload | After 24 hours without a new committed part. Abort multipart storage and remove temporary parts. An actively verifying sealed set remains protected until verified or definitively failed. |
| Verified unattached file | Seven days after verification. Retain the immutable reservation metadata needed to restore an expired blob under its original authorization. |
| Attached inputs, logs, output bytes and run detail | 30 days from the last service commit among terminal confirmation, result finalization and log closure. A missing event prevents expiry. Use service commit time even if a scheduler report describes an earlier finish. |
| Access and replay | Invitation, consumed verifier and sensitive replay lifetimes follow [access](access.md) and [API replay](../interfaces/api.md#replay-and-concurrent-mutations). Destroy invalidated secret envelopes immediately. Retain the audit identity of a revocation. |
| Run key | Preserve an irreversible keyed request fingerprint, principal, operation, key and expired run ID as a permanent tombstone. No file names, parameters, logs, tokens or bytes in this record. An expired replay cannot create work. |
| Host state | Retain unresolved trials, intents, workspaces and unsent reports. Reclaim a finished run's working files only after terminal, output and log acknowledgements are durable. Keep activation records and every activated release. An assignment list cannot prove that a superseded release has no queued pins. |
| Recipient copies | Remain under the recipient's control. Completed transfer scratch is removable after verification. No service action remotely deletes a local bundle or export. |

Expose the recorded UTC deadline as `Run.expires_at` after terminal
confirmation, result finalization and log closure have all committed.
Before then, the field is `null`. The deadline is based on the last of
those service commits. Reads and downloads preserve the recorded deadline.
`GET /runs` lists retained runs only and omits expired runs on every page.

A successful download, an offline worker, access revocation or cancellation request has no independent cleanup effect. On authorized retrieval after expiry, return `410 run_expired`. Preserve already verified local bytes and the last trustworthy receipt. Operators must distinguish active storage from encrypted backups. Restoring a backup must reapply expiry, revocation and tombstones before allowing access or admission.
