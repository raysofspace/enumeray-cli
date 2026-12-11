# Terminology and domain model

The service persists six principal entities. IDs are opaque and service-local. Any reference saved outside a session includes the HTTPS service origin. Except for the share reference, server IDs are canonical lower-case UUID strings.

| Term | Identity and ownership | Lifetime and invariant |
| --- | --- | --- |
| User | Account UUID for one issuer and subject | Verified email binds an invitation. An accepted grant belongs to the account, even after an address change. |
| Share | `sh_` and 32 lowercase hexadecimal digits, generated randomly by the author's CLI | One owner. Stable across rename, restart and updates. Zero or one active version. A copied name never identifies a project. |
| Version | Version UUID belonging to one share | Immutable public interface and private release digest. Reusing the same digest in the share resolves the same version. Superseded bytes remain available to pinned runs. |
| Worker | Worker UUID bound to one share and its owner's execution host | Short-lived credentials and a renewable lease authorize service calls. A process restart preserves the identity. |
| Run | Server UUID assigned at acceptance, owned by its submitter | Exactly one share, version, worker, effective request and eventual execution disposition. At most one durable assignment. |
| File | Blob UUID with verified byte length and SHA-256, named by a relative path within an inventory | Input or output purpose and authorization follow the owning context. A directory is an inventory entry without a blob. Equal contents grant no cross-run rights. |

```mermaid
erDiagram
    USER ||--o{ SHARE : owns
    SHARE ||--o{ VERSION : publishes
    SHARE ||--o| WORKER : binds
    USER ||--o{ RUN : submits
    VERSION ||--o{ RUN : pins
    WORKER ||--o{ RUN : executes
    RUN ||--o{ FILE : references
```

## Supporting records

* A **project** is the local author directory. A **release** is the exact read-only staged manifest, declared source and fixture bytes, plus the recorded runtime identity for a version. A **candidate** awaits activation. A **trial** is the owner's bounded check of that candidate.
* An **invitation** is a short-lived secret bound to a share and a verified address. Redemption creates **access**, a revocable right to inspect and submit. The **owner** manages access. A **recipient** uses it. Both may submit. An **operator** maintains infrastructure without an implicit product grant.
* A **lease** is the time-limited authority of one worker session. **Admission** is the atomic decision to accept a new run. An **assignment** gives one worker the responsibility to reconcile and execute that run. **Launch** is the attempt to start the actual process or external job.
* A **workspace** is the recipient's local directory. A **local ID** identifies the run there before submission. An optional **alias** names the same local ID. An **idempotency key** identifies one operation across transport retries. A **receipt** is the immutable acknowledgment of acceptance. It is separate from changing run observations.
* A **snapshot** is the immutable effective input tree. A **slot** is a declared, named file or directory. An **inventory** describes all named entries, including empty directories. A **result** is a finalized output inventory with a completeness flag. **Collection** materializes and verifies that inventory locally. An **export** is an additional copy.
* The **execution workspace** belongs to a single run on the author's host. Its **scratch directory** is the program's current directory. A **hook** is an author-supplied executable for inspecting, cancelling or fetching external work.
* **Unknown** records uncertainty about actual execution. **Pending** describes an operation whose prerequisites have yet to arrive. **Incomplete** describes a finalized result that lacks a successful, fully verified set. Each can be true independently of network availability.
