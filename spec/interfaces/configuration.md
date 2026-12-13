# Client configuration and sign-in

Enumeray 2 targets Linux and macOS for the initial CLI and execution fixtures. The service operator supplies an HTTPS origin and a registered public OIDC client. A distribution can ship service settings. A self-hosted installation can provide the following optional settings file. Neither party needs an additional project configuration.

```json
{
  "schema_version": 1,
  "service": "https://enumeray.example.org",
  "issuer": "https://identity.example.org/realms/tools",
  "client_id": "enumeray-cli"
}
```

`.example.org` denotes a sample deployment. The top-level object is closed. Each setting above is required in a file. Reject duplicate keys, URL credentials, query strings, fragments, redirects to untrusted origins, and a service path other than `/`. Normalize service scheme and DNS host to lower case, omit port 443 and the final slash. Append `/api/v2` once. Preserve case and path of the issuer. Use the system certificate store. A disposable test harness may use HTTP loopback explicitly configured at build time.

| Setting | Source in descending precedence | Default |
| --- | --- | --- |
| Configuration file | `ENUMERAY_CONFIG`, then user config location | `$XDG_CONFIG_HOME/enumeray/config.json` or `$HOME/.config/enumeray/config.json` |
| Deployment | Loaded file, then packaged settings | If neither exists, authenticated commands report missing configuration, exit 1 |
| Local state base | `XDG_STATE_HOME`, then `$HOME/.local/state` | Append `enumeray/` |
| Python executable | `ENUMERAY_SHARE_PYTHON`, then [runtime resolution](execution.md) | Checked only on the execution host |
| Working directory | `-C DIR`, then calling process directory | Resolve a relative `DIR` from the caller's directory before resolving other command paths |

`ENUMERAY_CONFIG` and `ENUMERAY_SHARE_PYTHON` must be absolute paths when set. Empty or relative XDG locations fall back to the next default. An explicit missing or malformed settings file fails closed. Help and version work without a deployment. No project, input, manifest or invitation may redirect the client, select credentials or change the issuer. Workspaces and journals include service and account bindings. On mismatch, fail before network mutation and report the required origin and account ID.

## Session protocol

1. `auth login` discovers the configured issuer's OIDC metadata at its `/.well-known/openid-configuration`, verifies the issuer exactly and uses the advertised device authorization and token endpoints over TLS. Request `openid email offline_access shares:read shares:manage runs:read runs:write` for the configured public client. The issuer must restrict the access token audience to the service.
2. Show the verification URI and user code on the interactive diagnostic channel. In JSON mode keep these on the controlling terminal. If a secure interactive channel is unavailable, fail before requesting a code. Never print the device code or tokens. Observe the issuer's polling interval, back off on `slow_down` and terminate on denial, expiry or interrupt.
3. Use the issuer's access token to call the [account endpoint](api.md#self-service-account). After `PUT /me` confirms the service account, save it and its credentials as the one active account for that origin in the user credential store (macOS Keychain or Linux Secret Service). `auth status` uses the read-only `GET /me`. If secure storage is unavailable, stop with guidance to configure it. Disallow cleartext fallback.
4. Serialize refresh by origin and account. Validate the refreshed token's issuer, subject and access token profile against the saved session. Before another network call, atomically save the rotated pair in the credential store with account synchronization pending. Use `PUT /me` with the refreshed access token, require the same account UUID and clear the pending marker. After interruption, finish that step with the saved pair. If its access token has expired, renew it with the saved refresh token before synchronizing. Retry an expired request once with its original identity and request key. If renewal or synchronization fails, return exit 1 with the sign-in or email verification action and preserve resumable state.
5. `auth logout` removes the user's local login, attempts issuer revocation when supported and reports revocation failure separately. A separately issued worker token can live until its expiry.

### Issuer requirements

The configured public client uses [OAuth device authorization](https://www.rfc-editor.org/rfc/rfc8628.html).
The issuer decides which verified users may obtain a token for the client and
the service. Use signed [JWT access tokens](https://www.rfc-editor.org/rfc/rfc9068.html)
with the access token type, exact configured service audience and configured
public client ID. Include the user subject and issuer-confirmed `email` and
`email_verified: true` claims in the access token. ID tokens and worker
tokens cannot authenticate this user flow. Require issuer-side [refresh token
rotation with reuse detection](https://www.rfc-editor.org/rfc/rfc9700.html#section-4.14.2)
for the public client.

The authenticated owner obtains a short-lived worker credential scoped to one
share and its bound worker ID. The worker uses it to acquire a lease before
claiming any work. A ready lease allows claims for its reported versions.
To inspect an assigned run,
read its inputs or report its results, the worker needs a live lease and that
run's assignment to its worker ID. See the [worker session protocol](../behaviour/workers.md#session-protocol).

Keep owner and worker secrets out of child processes, URLs, arguments, diagnostics, receipts and exported files. The invitation file is a deliberately secret, private handoff. Its format and consumption rules are in [access](../behaviour/access.md).
