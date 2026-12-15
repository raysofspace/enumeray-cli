# Codex goal for the first M5 slice

After the maintainer authorizes this slice, open Codex in a v2 service
worktree with its recorded CLI checkout and copy the full block into the
composer. Use the [service handoff](https://github.com/raysofspace/enumeray/blob/v2/PROGRESS.md)
and [M5 roadmap](https://github.com/raysofspace/enumeray/blob/v2/ROADMAP.md#m5-run-management).

```text
/goal Verify concurrent-run isolation for the first Enumeray 2 M5 slice.

Wait for explicit maintainer authorization before changing implementation or
running M5 fixtures. Fetch v2 in both repositories. Follow both AGENTS.md and
CONTRIBUTING.md files, PROGRESS.md and ROADMAP.md. Record the service base,
its CLI pin and the approved spec revisions. Preserve existing work. Inspect
service draft #70 and CLI draft #52 for prior evidence and the exact candidate
revisions. Reuse an existing fixture and implementation when they apply.

Verify the concurrent-run assertion in EX-01 and the physical workspace
identity relevant to it in CL-02. Use the normal CLI and service entry points
with disposable resources and synthetic fixture data. Show that both runs
are active at the same time. Give them identical relative filenames and
distinct contents. Verify that each run uses its own workspace and collects
its own expected result bytes. If a change is needed, use a fresh developer
in an isolated worktree. Start with a failing normal-entry assertion and
make the smallest conforming change.

Run spec-freeze on the committed candidate pair against the approved
revisions. Run the repository verification plan and affected profiles,
including the existing paired M5 runtime check. Record fixture setup, build
and product assertion results distinctly. Spawn a fresh read-only reviewer
with no inherited conversation. Give the reviewer the approved contracts,
assertions, exact base and candidate SHAs and check commands. Ask them
to derive expected behaviour before reading the diff. Withhold author
rationale and earlier findings until the first verdict.

Record reviewed assertion evidence and any gaps for the exact pair in
PROGRESS.md and the linked PRs. Follow the safety-stop rule in AGENTS.md.
End this goal with reviewed evidence or a recorded blocker. Hand any
implementation merge and remaining M5 scope back to the maintainer.
```
