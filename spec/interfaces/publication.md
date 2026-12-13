# Publication manifest

An author maintains one UTF-8 JSON object at the project root, `publication.json`. The [meter project](../examples/meter-readings/author/publication.json) is a complete example. A minimal executable project can use

```json
{
  "schema_version": 1,
  "name": "Hello world",
  "source": ["run"],
  "entrypoint": "run",
  "inputs": {
    "parameters": {"type": "object", "properties": {}, "additionalProperties": false},
    "files": {}
  },
  "outputs": {"hello.txt": {}}
}
```

An empty slot declaration means a required regular file. Install dependencies on the execution host, mark `run` executable and invoke `enumeray share .` from this directory. The [execution contract](execution.md) specifies how the worker calls it.

## Fields

Validate with [publication.schema.json](schemas/publication.schema.json) and then apply the cross-field and filesystem rules below. Reject unknown keys, duplicate JSON names at any depth, invalid Unicode and non-finite numbers. Interpret all paths relative to the project root under the [portable path rules](inputs-outputs.md#paths). Errors identify the offending JSON Pointer or relative path, without embedding its contents.

| Key | Required | Meaning |
| --- | --- | --- |
| `schema_version` | Yes | Integer `1` is the first revision of this document format for Enumeray 2. Reject any other revision before staging. |
| `name` | Yes | Nonblank public display name, 1–120 Unicode code points. An activation may override it with `--name`. |
| `description` | No | Up to 4,096 code points of plain public text. Omission means empty. |
| `source` | Yes | Nonempty list of distinct regular files or directories to include recursively. Each string is a literal path. |
| `entrypoint` | Yes | Regular file covered by `source`. Use an executable or declare Python. No arguments, shell expansion or search by program name. |
| `runtime` | No | `{"python":"3.12"}` requests a specific Python 3 major and minor for the entrypoint. Omission selects direct execution. |
| `inputs` | Yes | Closed `parameters` declaration and `files` map. See [inputs and outputs](inputs-outputs.md). |
| `outputs` | Yes | Map of declared output slots. `{}` is valid for a job whose only deliverables are its outcome and logs. |
| `hooks` | No | A required `status` and optional `cancel` and `fetch` when present. Each is an executable file covered by `source`. Presence selects [external execution](execution.md#external-execution). |
| `execution_budget_seconds` | No | Elapsed seconds from 1 through 4,294,967,295 after execution starts before requesting cancellation. An external workflow requires `hooks.cancel` to use this setting. See [execution budgets](../behaviour/runs.md#execution-budget). |
| `smoke_test` | No | A fixture directory containing `inputs/` and `expected/`. Presence makes the trial an activation prerequisite. |
| `smoke_test_timeout_seconds` | No | Time budget for the declared smoke trial in whole seconds from 1 through 4,294,967,295. Requires `smoke_test`. Default 120. |

`name`, `description`, the input and output contracts, and derived capabilities may be shown to authorized users. Keep source paths and contents, fixture contents, host settings, environment and hook internals on the execution host. Manage access through the service. Store credentials in the secure credential store. Every default, label and description is visible to recipients.

## Recipient guidance

Use `description` to explain how an invited recipient can prepare their own
data and interpret the outputs. For files with a required format, give the
headers, units and conventions a recipient needs. Explain how the main
parameters affect the result. A short worked example can show synthetic input,
a submit command to run from the initialized workspace and the expected output.
`enumeray describe SHARE` presents the text for the active version. `enumeray init SHARE`
shows it alongside the paths it prepares. A collected result retains the
description from its [pinned version](api.md#description-on-an-accepted-run).
See the [meter publication](../examples/meter-readings/author/publication.json).

## Stage a candidate

1. Open a regular manifest beneath the project root. Resolve each source root independently. Reject overlaps between source roots, the manifest and the smoke fixture. Reject paths outside the root, missing declarations and unsupported nodes, including links inside selected directories. Include necessary parent directories, excluding their unselected siblings.
2. Copy the manifest, selected tree and declared fixture to a private staging directory outside the selected tree. Include hidden files belonging to selected directories subject to the reserved-name rules. The author is responsible for selecting safe contents. A dependency lock enters the release only when selected. Enumeray performs no dependency installation.
3. Check identity and size before and after each read, compare the directory inventory again, and abort on replacement or mutation. Verify copied lengths and SHA-256 from the staged bytes. Use stable directory handles and no-follow operations throughout. Preserve the executable flag and empty directories. Exclude host ownership, timestamps and elevated permission bits. Validate the staged entrypoint, hooks, fixture and runtime.
4. Compute the digest below, flush and atomically install an immutable release. Reuse an existing release only after verifying it. Bind the candidate to this digest and the selected host runtime. Any mismatch fails closed. Keep any release still needed by a trial. Use the [release reclamation rules](../behaviour/sharing.md#reclaim-staged-releases) for a superseded staged copy. Execution never falls back to the editable directory.
5. Register the public interface and digest under the stable share. Apply the trial gate, then atomically activate the selected version and display name. Competing activations must compare the previously observed active version and [activation sequence](api.md#candidate-activation). A losing writer refreshes the share and reports the conflict. Carry out a requested invitation after successful activation.

## Version identity

Compute `SHA-256`, lower-case hexadecimal, over the UTF-8 bytes of one JSON object serialized with the RFC 8785 JSON Canonicalization Scheme (JCS). Reject numbers that cannot be represented under the [numeric rules](inputs-outputs.md#parameter-declarations).

| Member | Exact value |
| --- | --- |
| `manifest` | The parsed manifest as written, before defaults or CLI overrides. |
| `entries` | All source and fixture nodes, including ancestor directories below the project root. Omit the separately represented manifest. Sort by ascending unsigned UTF-8 bytes of path. |
| `runtime` | `{"kind":"executable"}` for a direct entrypoint. For Python use exactly `kind` (the string `python`), `name` (requested command name such as `python3.12`), `version` (actual full version such as `3.12.8`) and `sha256` (lower-case hex digest of the interpreter file). |

A directory record has exactly `path` and `kind: "directory"`. A regular file record has `path`, `kind: "file"`, `size` (byte count), `sha256` (64 lower-case hexadecimal characters) and `executable` (boolean, true if any execute bit was set). The root has no record. These release records are local and carry no storage IDs. Arrays preserve order except for the explicitly sorted inventory.

Manifest key order, whitespace, the absolute installation path, `--name` and accountholder changes to access have no effect on the digest. A changed fixture byte, script execute bit, manifest name, declared trial timeout, execution budget or verified Python binary changes it. Two different shares can have the same digest and always have separate version identities. The digest covers the declared release. Site libraries and mutable external services remain the author's responsibility.

The [executable Hello world example](../examples/hello-world/author/publication.json) supplies a digest test vector. Its LF-terminated [run file](../examples/hello-world/author/run) is 60 bytes, executable and has SHA-256 `ecfad81c9cc2bfd3ac3fb1fe7528bba79753c25a4a78a614b8a6fe2ee8b701a0`. Using the linked manifest exactly, the release digest is `d4e426d2c91f5e01109c01b50bbbd1fdc504e4d1d6328d4a7992409c9ba794ff`.

## Smoke trial

The fixture root contains exactly `inputs/` and `expected/`. Apply the normal effective-input rules to `inputs/`, with no CLI overrides. Validate `expected/` as a complete declared output tree before launch. The [meter fixture](../examples/meter-readings/author/examples/smoke/inputs/parameters.json) sets the threshold to 120 and expects [one report](../examples/meter-readings/author/examples/smoke/expected/exceptions.csv).

A publication can pair the fixture path with a five-minute deadline.

```json
{
  "smoke_test": "examples/smoke",
  "smoke_test_timeout_seconds": 300
}
```

The owner stores a fresh registration key before candidate registration. The service reserves the trial UUID and returns it on retries. Before launch the owner worker durably records the candidate digest, trial UUID, private workspace, start and absolute deadline. It runs the **staged candidate** under the same entrypoint, runtime, hook and output rules as a user run. Keep fixture bytes, trial logs and results private to the owner. This is a local trial with no recipient assignment or downloadable result. An absent `smoke_test` skips program execution during sharing.

A trial passes only if the program succeeds, all required outputs exist, and the complete generated tree matches `expected/` by path, kind and exact bytes, including optional output presence, empty directories, encoding and line endings. Extra output also fails the trial. The worker applies the [declared trial budget](../behaviour/sharing.md#trial)
from the first recorded start. Persist the pass before the recorded
deadline. On timeout, block activation, request safe cancellation when
supported and continue reconciling outstanding work. Preserve the
original deadline and trial identity through interruptions. An edited
timeout applies to a new candidate and cannot extend that deadline. Reuse a recorded pass on restart or rename only if the release digest, worker and service’s latest registered trial UUID still match. A later deliberate attempt after a confirmed failure gets a fresh trial ID. Never start a second trial to resolve an uncertain launch.

Report mismatched paths, trial status and the still-active version to the owner. Failed staging, comparison, timeout or unresolved execution leaves the prior active pointer intact. A first publication that fails remains unavailable.
