# Working on Enumeray 2

**Enumeray 2 is a clean-slate implementation.** The Enumeray 2 specification
defines the intended product. First-generation source code is available as
reference material at `v1-final`. Reuse individual components only when they
satisfy documented requirements. Backward compatibility with first-generation
interfaces, data structures, commands and internal abstractions is outside the
scope of the rewrite unless explicitly specified.

## Resume work

Check the current branch, local edits and open PRs first. When working in a
service checkout, read its `AGENTS.md`, `PROGRESS.md` and the next milestone
in `ROADMAP.md` on v2. Check the service's recorded public pin against this
checkout. Keep delivery status in that one progress record. For standalone
public changes, use the requested feature and its catalogue evidence here.
The service checkout's `CODEX-GOAL.md` coordinates delivery through M10.
Use the [first M5 slice goal](CODEX-GOAL-M5-ISOLATION.md) after the maintainer
authorizes concurrent-run isolation.

## Start with the specification

The [specification](spec/README.md) is the primary product artefact for developers
and AI agents. Follow the [specification-first workflow](spec/README.md#specification-first-development).

1. Find the [journey](spec/product/user-journeys.md), the [feature ID](spec/FEATURES.md),
   its owning contract and the [acceptance case](spec/verification/acceptance.md).
   For tooling or governance, identify the milestone and checks it protects.
2. Treat the specification as read-only during implementation. Follow
   [spec approval](#spec-approval) when the contract needs a decision. Fix
   drift in code, tests or derived copy against the approved contract.
3. Derive help, documentation and landing page claims from the same contract.
   Check the target release before claiming availability. Regenerate affected
   references from their canonical sources.
4. Report IDs, checks, exact revisions, any v1 component reused and why, changes
   in complexity, and remaining gaps. Update status only with the evidence
   required by the catalogue. Passing fixtures alone cannot verify a feature.

### Spec approval

Record the approved CLI commit. For standalone work run
`scripts/verify.sh spec-freeze --base APPROVED_CLI_REF` on each committed
implementation candidate before integration. For paired work use the
service's approved revision and pin and run its paired freeze check.
The public `spec/` tree must match its approved tree byte for byte.

When the service advances its gitlink, the maintainer allows its link
generator to update only the CLI commit SHA in existing public URLs in
the service `spec/` tree. The paired freeze check verifies that exception.

Get explicit maintainer approval for every other specification edit,
including architecture, schemas, examples, acceptance cases and catalogue
updates. Cite the feature or milestone, owning clauses, intended observable
behaviour and affected assertions. Hold dependent work while the decision
is open. Land approved spec changes in separate PRs before implementing the
affected behaviour. Record the new approved revisions and rerun affected
checks. Apply the catalogue's evidence requirements to every proposed
status update.

## Independent feature review

Explicitly spawn a fresh reviewer for each feature slice. Give the
reviewer a read-only role and no inherited conversation. Use
`fork_turns="none"` where available or start a new Codex review chat.
Provide the milestone, feature IDs, approved contracts and acceptance
cases, exact base and candidate revisions for each affected repository,
and reproducible check commands.

Ask the reviewer to derive the expected behaviour before inspecting the
diff and tests. Withhold the author's rationale and earlier findings until
the first verdict. Record evidence per acceptance assertion under its
feature ID, with the milestone, contract clause, reproducible command or
code reference, observed result, exact tested revisions and any evidence
gap. Count receipts, assignments and actual launches independently in
replay checks. Use controlled interleavings for races and small configured
limits for capacity assertions.

The coordinator routes findings to the developer in Codex. The developer
returns the fix commit and check results. Record reviewed revisions,
evidence and unresolved findings in the linked PRs. Resolve blocking
findings and recheck the final candidate revisions before integration.
Spawn a fresh reviewer for the combined milestone exit criteria before
advancing the handoff.

## Handle a Codex safety stop

Treat a safety stop as a checkpoint for the affected slice. End automatic
retries for that slice. Preserve the candidate commits and record the service
and CLI SHAs, the last passing check and any outstanding assertion in the
service `PROGRESS.md`. A required assertion stays open until evidence covers
it on the candidate pair.

Review the notice and any available findings. Use Codex's Resume option only
after confirming the work can safely continue and the maintainer's holds and
approvals allow it. For recurring stops, give the maintainer the exact notice,
turn times and intended check for Codex Feedback. Keep credentials and user
data out of that report.

## Boundaries

Keep the smallest working change. Each new crate, dependency, persisted field,
table, command or flag needs a concrete use. Inspect v1 code with
`git show v1-final:path/to/file`. For reuse, isolate the required behaviour and bring
across the relevant safety and failure tests. Pay particular attention to safe
paths, multipart transfers, verified resume, credential handling, authorization,
idempotency, cancellation and recovery. Never weaken a test to fit a port.

Keep worker connections outbound. Use disposable storage, accounts and run
directories. Keep real credentials, invitation tokens and user data out of
source, logs and fixtures. Preserve installed v1 data, matching binaries and
historical evidence. Source checks alone cannot authorize a release.

This repository owns the public CLI, client, contracts, outbound worker,
transfers, guides and reference examples. Keep private implementations and
operational data in the service repository.

## Branch and review rules

- Read [CONTRIBUTING.md](CONTRIBUTING.md). Inspect both repositories when
  paired and preserve unrelated edits, untracked work and existing checkouts.
  Fetch the actual target and use a separate workspace for concurrent features.
  Branch `feature/v2-<topic>` from `origin/v2`. Open draft PRs against `v2`.
  Use `v1-maintenance` for requested first-generation fixes. Leave `main` on v1
  until a separately approved cutover.
- In the PR flow, scoped commits and pushes may proceed without separate
  confirmation. Respect narrower user instructions. For an explicit `main`
  task use the existing main checkouts, fast-forward first and record both
  starting SHAs. Skip feature branches, worktrees and PRs. Leave changes
  uncommitted until explicitly authorized to commit and push. Report a blocked
  push without force-pushing or silently changing the workflow.
- Record explicit maintainer authorization before merging. The maintainer can
  authorize routine implementation merges once at goal launch or per PR.
  Spec proposals require the approval above. Resolve blocking findings and
  check CI on the exact candidate revisions before integrating.
- The coordinator integrates one paired change at a time. Link PRs and push
  the public change first. Review the entire public range and require
  passing affected paired runtime assertions on both PR heads before the
  public merge. Pin the final merged public SHA in the service, regenerate
  derivatives, and rerun affected tests on the final pair before the
  service merge. Rerun the freeze check for implementation PRs. Recheck
  affected evidence when a reviewed revision changes. Root-only work keeps
  the pin. A public-only change can be adopted in a later pin PR.
- After merge, fast-forward local targets and initialize the recorded submodule
  recursively. Check each merged branch for later work before removing it
  locally and remotely. Archive clean temporary worktrees, preserving unrelated
  files and evidence. Skip PR cleanup for explicit main work.

## Verification

Preview `scripts/verify.sh plan --area full` and run `scripts/verify.sh full`.
Add focused regression tests and register new checks in the script. Keep the
contract checker and examples in sync with the catalogue. Keep local evidence
separate from CI. Never dispatch hosted workflows solely for measurements.

For M1, use the service checkout's Hello World runtime gate on the paired
Linux runner. The paired test exercises the compiled CLI and service over
the normal authenticated path. Include its result for both candidate heads
and the final service pin when integrating a paired M1 change.
