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
| Working directory | `-C DIR`, then calling process directory | Applied before resolving command paths |

Overrides must be absolute filesystem paths. Empty or relative XDG locations fall back to the next default. An explicit missing or malformed settings file fails closed. Help and version work without a deployment. No project, input, manifest or invitation may redirect the client, select credentials or change the issuer. Workspaces and journals include service and account bindings. On mismatch, fail before network mutation and report the required origin and account ID.

## Session protocol

1. `auth login` discovers the configured issuer's OIDC metadata at its `/.well-known/openid-configuration`, verifies the issuer exactly and uses the advertised device authorization and token endpoints over TLS. Request `openid email offline_access shares:read shares:manage runs:read runs:write` for the configured public client. The issuer must restrict the access token audience to the service.
2. Show the verification URI and user code on the interactive diagnostic channel. In JSON mode keep these on the controlling terminal. If a secure interactive channel is unavailable, fail before requesting a code. Never print the device code or tokens. Observe the issuer's polling interval, back off on `slow_down` and terminate on denial, expiry or interrupt.
3. Validate issuer, audience, signature, time bounds and subject. Use `GET /me` to resolve the account and verified email. Save one active account per origin in the user credential store (macOS Keychain or Linux Secret Service). On hosts lacking a secure store fail with actionable guidance to configure one. Disallow cleartext fallback.
4. Serialize refresh by origin and account, atomically replace rotated tokens and retry an expired request once with its original identity. If renewal fails, return exit 1 and preserve resumable state. `auth logout` removes the user's local login, attempts issuer revocation when supported and reports revocation failure separately. A separately issued worker token can live until its expiry.

The authenticated owner obtains a short-lived worker credential scoped to one
share and its bound worker ID. The worker uses it to acquire a lease before
claiming any work. A ready lease allows claims for its reported versions.
To inspect an assigned run,
read its inputs or report its results, the worker needs a live lease and that
run's assignment to its worker ID. See the [worker session protocol](../behaviour/workers.md#session-protocol).

Keep owner and worker secrets out of child processes, URLs, arguments, diagnostics, receipts and exported files. The invitation file is a deliberately secret, private handoff. Its format and consumption rules are in [access](../behaviour/access.md).
