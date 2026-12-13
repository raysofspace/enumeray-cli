# Product vision and scope

Enumeray lets someone use a program on the author's machine with their own data. The author supplies the executable and its contract. The recipient supplies inputs and gets a reproducible record of what ran and what came back. A developer can share a meter checker, a binary image tool or a simulation through the same two operations.

```sh
# Author, in the project directory
enumeray share .

# Authorized recipient, in a directory with prepared inputs
enumeray submit SHARE --wait
```

`SHARE` stands for the reference the author printed. Sign-in is a prerequisite. For first access the author adds `--with EMAIL` and hands over a private file. The recipient adds `--invite-file PATH`. Once redeemed, ordinary use needs only the reference or a workspace default.

## Goals

* Keep the program in its working environment. The author chooses how it runs and can use the same file interface and hooks with different execution backends. Both parties initiate outbound HTTPS. The execution host needs no externally reachable port, public IP, reverse tunnel or recipient login.
* Make a file-based program usable across languages and disciplines. Any author who can adapt it to two directory arguments can expose it. The recipient needs no scheduler account, interpreter, compiler or source checkout.
* Require at most one authored Enumeray configuration per side. `publication.json` is required. `inputs/parameters.json` is optional when defaults suffice. Program files, data and optional dependency locks remain ordinary files.
* Make retries distinguishable from new work. Preserve actual input bytes, selected version, identity, logs, outcome and verified results through disconnections.
* Restrict each participant to the data and actions needed for their role. State the trust boundary before a recipient submits.

## First delivery

| Included | Boundary |
| --- | --- |
| Signed-in individual owners and recipients | Private, verified-email invitations and explicit revocation. A reference identifies a share. It grants no access. |
| Foreground worker on the owner's trusted host | One persistent worker identity per share. Concurrent runs get separate workspaces. Host or site provides dependencies and isolation. |
| Direct processes and external jobs | Authors choose the backend and supply its launcher and hooks. Direct and external execution have separate qualification criteria. |
| File and parameter exchange | Structured scalars, file and directory slots, resumable verified transfers, retained partial results. A service may be wrapped as a finite file-to-file invocation. |
| Human and scripted use | CLI and authenticated HTTP API. The service stores metadata and transferred data. Source and fixtures remain with the author. |

Browser forms, managed execution of uploaded code, multi-tenant site workers, public discovery, access requests, interactive stdin, live inference endpoints, scheduler-specific API modes, standalone storage utilities, billing and release distribution are outside this baseline. A future change must identify its user journey, owner, security model and measurable acceptance case.

## Trust and success criteria

Recipients trust the author with submitted data. Owners trust the executable, wrapper and site, and must treat input contents as untrusted. The service and its storage operators are trusted with transferred bytes. Private transport and invitations do not sandbox a malicious program. Use a dedicated low-privilege account and appropriate host isolation.

Core qualification exercises private sharing and direct execution through the
paired product. External execution qualification uses the same CLI flow with
a real author-supplied launcher and hooks. Record the scope of each claim
against the [qualification criteria](../verification/acceptance.md#exit-criteria).
A successful command, a successful program and a complete local collection are
three independently observable facts.
