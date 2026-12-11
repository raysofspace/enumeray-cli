# Enumeray 2 public specification

**Design baseline for review.** This directory defines the next product. The examples can run as ordinary programs today. The CLI transcripts and HTTP endpoints describe the implementation to build. Existing release manuals continue to describe their own versions.

Start with the [feature catalogue](FEATURES.md), then follow the [meter journey](verification/acceptance.md#canonical-meter-journey). Each feature links to its contract and an observable case.

| Reader's question | Authoritative source |
| --- | --- |
| Who uses Enumeray and what is in scope? | [Vision and scope](product/vision.md) |
| What does each entity mean? | [Terminology and domain model](product/terminology.md) |
| How do people complete real tasks? | [User journeys](product/user-journeys.md) |
| What commands, flags, configuration and machine output can I use? | [CLI](interfaces/cli.md) · [Configuration and login](interfaces/configuration.md) |
| How do I package a program? | [Publication](interfaces/publication.md) · [Inputs and outputs](interfaces/inputs-outputs.md) · [Execution](interfaces/execution.md) |
| Which files belong to each party? | [Workspace](interfaces/workspace.md) · [Reference run record](verification/meter-run.json) |
| What controls activation, access and availability? | [Sharing](behaviour/sharing.md) · [Access](behaviour/access.md) · [Workers](behaviour/workers.md) |
| How do long jobs and failures behave? | [Runs](behaviour/runs.md) · [Logs](behaviour/logging.md) · [Recovery](behaviour/recovery.md) |
| How are files protected and retained? | [Transfers](behaviour/transfers.md) · [Retention](behaviour/retention.md) |
| How do clients and workers call the service? | [HTTP and worker protocol](interfaces/api.md) · [OpenAPI 3.1](interfaces/openapi.yaml) |
| What proves the behaviour? | [Executable examples](examples/README.md) · [Acceptance criteria](verification/acceptance.md) |

## Specification-first development

**The specification is the primary product artefact for Enumeray 2.** Developers
and AI agents use it to decide what to build, what automated tests must prove,
what the documentation website teaches and what the landing page can claim.

1. Find the [user journey](product/user-journeys.md) and [feature ID](FEATURES.md).
   Read its owning contract and [acceptance case](verification/acceptance.md).
   For a new capability, define the journey, assign a stable ID and write the
   observable acceptance criteria before implementation.
2. If the intended behaviour changes, update the owning contract first, including
   affected schemas, examples and acceptance cases. These changes can share a PR
   with the implementation. If the intent already matches the contract, correct
   the code, test or copy that drifted. Record unresolved product decisions as
   **Proposed** and surface the exact question for review.
3. Derive automated tests from the acceptance case. Exercise the normal entry
   point, including specified failures and recovery. Check the implementation
   against those tests and correct any obsolete expectations.
4. Update affected help, guides and documentation website examples from the
   contract. Regenerate derived references from their canonical sources.
   Trace each landing page claim to a feature and check availability against
   the target release. Label planned behaviour explicitly.
5. In review, cite the feature ID, relevant contract, automated checks and evidence
   for the tested revisions. Update the [catalogue status](FEATURES.md) only
   when its evidence criteria are met.

For example, [IO-05](verification/acceptance.md#io-05) requires retaining verified
partial files after failure. The collector must preserve them, the test must
compare their bytes and check `complete: false`, and the guide must explain that
a successful collection can contain an incomplete result. A landing page claim
about recovery must respect that same limit.

## Contract ownership

Use [OpenAPI](interfaces/openapi.yaml) for wire shapes, methods, security schemes and responses. Its relative references resolve from that file. [Publication](interfaces/schemas/publication.schema.json), [parameter declaration](interfaces/schemas/parameters.schema.json) and [run record](interfaces/schemas/run.schema.json) use JSON Schema Draft 2020-12. Preserve the directory layout when distributing these documents. Validate the parameter declaration first, then use that declaration to validate effective values. Load YAML references as structured data when validating a run record. Do not fetch arbitrary remote schemas.

The CLI reference owns syntax and exit codes. The behaviour and interface chapters supply ordering, invariants, cross-field checks, recovery and authorizations that structural schemas cannot express. Examples demonstrate those rules. Resolve disagreements in the owning contract and update the examples and cases together. No parallel definition in a site page, help generator or test fixture may silently override a contract.

## Change and compatibility rules

* `2` names the product generation and API major. `schema_version: 1` names the initial revision of each local format. A client must fail explicitly on an unsupported major or persisted format before changing state.
* Record observable breaking changes under a new major or file revision and define an explicit migration. Closed object shapes make even new response keys potentially breaking.
* Validate examples with the adjacent schemas and verify exact expected bytes. Keep program behaviour, API acceptance and platform qualification as distinct evidence.
