# Contributing to the public workspace

## Feature development

The specification is the primary product artefact. Start with the
[specification](spec/README.md) and follow [AGENTS.md](AGENTS.md) for the
branch, review and evidence rules. First identify the relevant journey, feature
ID, contract and acceptance case. For a change in intent, update those sources
before code. Add observable tests, implement the smallest working change and
derive help, documentation and landing copy from the same contract. Label
planned behaviour accurately.

Fetch the real target, branch `feature/v2-<topic>` from `origin/v2` in a clean
workspace and open a draft PR targeting `v2`. Record changes in complexity and
cite evidence in the PR template. Keep security, recovery and negative cases
with the capability they protect. A passing schema, program fixture or build
alone leaves the corresponding feature unverified.

Use `git show v1-final:path/to/file` to examine historical solutions. Copy a
component only after identifying the requirement it satisfies and the tests
that establish its safety in this architecture. A release needs its own
qualification and authorization.

## Build and local checks

Use Rust 1.98.1 with rustfmt and Clippy, Python 3.12 and a C++17 compiler on
Linux or macOS. Run the following in a trusted checkout. The examples execute
repository programs locally.

```sh
python3.12 -m venv .venv
. .venv/bin/activate
python -m pip install -r scripts/requirements-spec.txt
scripts/verify.sh plan --area full
scripts/verify.sh full
```

- `spec` (also `validate`) checks links, feature and acceptance pairs, local
  schema references, OpenAPI operations, publication and run examples,
  invalid records, and exact meter bytes. It runs offline after installation.
- `rust` runs format, lint, locked build and process tests.
- `examples` compiles the C++ fixture and runs the seven local examples,
  including default, failure, cancellation, trial and directory cases. It also
  checks the reference Slurm wrapper with disposable command fixtures. The
  [bounded Slurm journey](spec/verification/acceptance.md#bounded-slurm-journey)
  requires a separate approved host.

Run one profile with `scripts/verify.sh spec`, `scripts/verify.sh rust` or
`scripts/verify.sh examples`. Register new checks in the script and ensure the
full CI profile exercises them.

## Coordinating changes

When paired, consult the service's v2 `PROGRESS.md` and `ROADMAP.md` for the
current milestone, decisions and outstanding checks. Record partial work in
the companion PR and hand off the public revision for the service progress
update. Keep the public catalogue authoritative for feature status.

This repository is independently buildable. For changes that also affect the
service, link the two PRs. Merge this PR first and give the service the final
merged commit, including after a squash. Verify the service with that exact
revision. Preserve the public licence and keep operational secrets and private
deployment details out of this repository.
