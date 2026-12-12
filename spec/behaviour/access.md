# Private access and invitations

Every operation authenticates the principal and checks the requested object, action and service. Scope permits an action class. Ownership, grant or assignment authorizes the particular object. Deny by default. A reference, a checksum and a guessed blob ID each convey zero authority.

| Participant | Allowed |
| --- | --- |
| Owner | Reserve and activate their share, bind its worker, list and inspect their published shares, manage invitations and grants, submit and manage their own runs. |
| Verified recipient | Redeem a valid invitation. While granted, list accessible shares, inspect their private descriptions and publisher identities, stage inputs and submit. |
| Submitter | List, observe, request cancellation and collect their own accepted runs through retention, even after revocation or supersession. |
| Bound worker | Use the current lease to handle only its share's assignments, read assigned inputs and upload logs and outputs. No account management. |
| Other users | No share discovery, description, grants, blob access or run visibility. |

Authors operate the host that processes submitted data. The service gives no general right to browse other submitters' runs to a share owner. Worker rights are constrained by [the protocol](workers.md).

## Handoff

1. Trim outer ASCII space and tab and lowercase the entire ASCII mailbox. Accept a single address matching the [wire schema](../interfaces/openapi.yaml), without display name, comments, multiple recipients or alias folding. A deployment must verify address ownership and treat normalized addresses as unique among verified accounts.
2. Generate 32 cryptographically random bytes and encode as unpadded base64url. Bind the token to service, share, owner, normalized recipient, issuance and a seven-day expiry. Store a verifier. Protect any short-lived replay response separately. Rotate outstanding invitations for the same recipient atomically. An existing grant requires explicit revocation before a new invitation.
3. Save exactly the `Invitation` response fields (`schema_version, service, share, email, token, expires_at`) at `.enumeray/invitations/<random-uuid>.json` under the share project for `share --with` or the selected working directory for `access invite`. Use an exclusive 0600 regular file under a 0700 directory, refusing links or insecure existing parents. Sync before reporting the path. On a write error, preserve the operation key to recover the same response, or rotate if expired.
4. Share privately outside Enumeray. The recipient checks the expected service and reference, protects their copy and passes only its path. Reject links and group/world-accessible copies. The CLI strictly parses the file and matches origin, share, expiry and verified address before sending the token in an authenticated request body to its configured service. The server independently checks token, account, share and server time.
5. Under one lock, consume the outstanding invitation and bind access to the verified account ID. The same account can recover an ambiguous redemption without issuing a second grant. Once the file expires, check existing access via `describe` and proceed without the file if already granted. An expired file cannot create access. A different account, tampering, expiry, rotation or prior revocation must fail. An already authorized account can submit without the file. Keep the original file under user control.

## Revocation boundary

Revoke by the normalized address used for issuance, including after an account changes address. In one transaction invalidate all outstanding invitations and the granted subject for that address. Invalidate sensitive replay responses. Never recreate a revoked grant on a late retry. A later fresh invitation can establish access again. No recipient may delegate access.

Revocation and run admission serialize on the same share. If revocation commits first, reject fresh admission even with completed uploads. If acceptance commits first, permit exact receipt recovery and all normal submitter actions for that run. Stop new input uploads and expire unbound bytes under [retention](retention.md). Omit the share from any [list page](../interfaces/api.md#list-accessible-shares) read after the grant is revoked.

## Secret boundaries

Only the protected credential store, authenticated token exchange, short-lived encrypted replay envelope and private file may contain their corresponding secrets. Never include a token in CLI arguments, logs, status records, command JSON, exports, analytics, crash reports, query strings or process environments. Log the operation, actor, share, outcome and request ID instead. Do not retain request bodies for sensitive endpoints.
