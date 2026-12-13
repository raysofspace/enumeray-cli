# Parameters, inputs and outputs

Each version defines `inputs.parameters`, `inputs.files` and `outputs`. An authorized client works from that version's public description. The service validates the effective request under the same version inside admission. The worker verifies its staged inventory against the pinned contract before launch.

## Parameter declarations

The [parameter declaration schema](schemas/parameters.schema.json) validates the **schema written by the author**. Use that validated declaration itself as a JSON Schema Draft 2020-12 validator for each effective `parameters.json`. A typical declaration is

```json
{
  "type": "object",
  "properties": {
    "max_kwh": {"type": "number", "minimum": 0, "default": 100}
  },
  "additionalProperties": false
}
```

* Declare up to 256 top-level keys, each matching `^[A-Za-z_][A-Za-z0-9_]{0,63}$`. Keys are case-sensitive. `required` is an optional array of distinct declared names, defaulting to empty. `properties` and `additionalProperties: false` are mandatory even for an empty object.
* Each property has exactly one `type`. A `string` may bound length in Unicode code points with `minLength` and `maxLength`. A `number` or `integer` may use inclusive `minimum` and `maximum` of its own type. An `integer` denotes a mathematical integer. A `boolean` accepts only JSON `true` and `false`. Nested values, nulls and string-to-number conversions are excluded.
* Each property may have `title`, `description`, a nonempty distinct `enum` and a `default`. Reject reversed bounds, enumeration members outside the declared type or bounds, unknown required keys and defaults that fail any constraint. Reject other keywords, including remote schema references. Descriptions and titles have no executable semantics.
* Decode UTF-8 JSON with duplicate-name rejection throughout. Use finite IEEE 754 binary64 numbers and enforce the safe range −9,007,199,254,740,991 to 9,007,199,254,740,991 for integer-valued numbers. Reject non-finite or overflowing inputs. Use strings for exact high-precision quantities.

## Effective values

1. Read the selected input root's optional regular `parameters.json`. A missing file means `{}`. Empty bytes, a non-object root, malformed JSON or an undeclared name fail validation.
2. Apply each `--set KEY=JSON` from left to right, splitting at the first `=`. Reject unknown keys, malformed JSON, arrays, objects and null immediately. The last occurrence replaces the entire previous value. The effective value must have the declared type.
3. Insert a declared default for each absent key that has one, including required keys. Missing optional keys without defaults remain absent. Preserve explicit `false`, `0` and `""`. Validate every constraint, including `required`. Never infer defaults for a missing file or directory.
4. When submitting, save the effective object in the request and as `inputs/parameters.json` in the frozen snapshot, including `{}` when empty. Use RFC 8785 canonical UTF-8 for generated parameter bytes, with no trailing newline. The service applies the same default and validation procedure to API requests. The worker writes these effective values in exactly the same encoding. The reserved parameter file has no separate upload or inventory entry.

The [meter example](../examples/meter-readings/author/publication.json) turns `{}` into `{"max_kwh":100}`. Overriding it with `--set max_kwh=120` selects only the row for M-02. Values `-1`, `null` and `"120"` all fail for this field. A CLI input error leaves no pending upload. A direct API client must pass the same checks before acceptance.

## Slots

`inputs.files` and `outputs` map exact top-level names to closed slot declarations. Both maps accept `{}`. Values use these fields.

| Field | Applies to | Meaning when present | Default |
| --- | --- | --- | --- |
| `kind` | Both maps | `file` for one regular file or `directory` for one directory tree | `file` |
| `required` | Both maps | Require the named entry with the declared kind | `true` |
| `label` | Both maps | Nonblank public display label of up to 120 code points | Slot name |
| `accept` | File input | List of extensions such as `[".csv"]` to assist file selection | No hints |
| `media_type` | File output | Lower-case type/subtype with no parameters, such as `text/csv` | `application/octet-stream` |

Extension and media hints concern presentation. They establish neither content validity nor safety. The exact slot name controls staging. Content parsing and domain validation belong to the author program. For directories, write `{"kind":"directory"}` in the same map. File and directory declarations share a namespace within each map. Input and output roots are distinct, so a name may appear in both. Reserve `parameters.json` under case folding at the input root only.

An empty file satisfies a file slot. An empty directory satisfies a directory slot. A missing optional slot contributes zero entries. `init` can create zero-byte required files and empty required directories as templates. It cannot infer valid domain content. Recipients can supply all inputs directly without scaffolding.

## Paths

Apply these rules before selecting source, evaluating fixtures, opening uploads, staging, publishing results and materializing downloads. The inventory path is always relative to its own logical root. Local paths supplied as command arguments identify the root and follow their separate CLI rules.

* Require valid UTF-8 in Unicode NFC. Reject absolute paths, drive prefixes, backslashes, empty components, `.` and `..`, control characters U+0000–001F and U+007F–009F, and the characters `: * ? " < > |`. Separate components with one forward slash. A component may contain internal spaces. Reject a trailing space or period. Do not URL-decode or silently rewrite names.
* Each component occupies at most 255 UTF-8 bytes. Total length is at most 1,024 UTF-8 bytes, including separators, with at most 32 components. Each slot name is exactly one component.
* Reserve `.enumeray`, `.git`, `.hg`, `.svn` and `.ssh` at any depth. Reject device stems `CON`, `PRN`, `AUX`, `NUL`, `COM1` through `COM9` and `LPT1` through `LPT9`, including with an extension. Compare reserved names case-insensitively. Apply Unicode default case folding followed by NFC to each component for collision detection. Distinct siblings must have distinct folded keys. Preserve the author's or sender's exact accepted spelling.
* Reject duplicate paths, conflicting ancestors, missing parent directory records and file-as-parent conflicts. A declared directory covers its descendants. Reject undeclared entries in submitted inputs and smoke fixtures. Enumeray transfer journals and bookkeeping belong outside the data roots.
* Accept only actual directories and regular files. Reject links (symbolic links and multiply linked regular files), device nodes, sockets, FIFOs and mount crossings inside selected trees. Traverse from a trusted open root using no-follow, handle-relative operations and reject changed identity. Recheck destination parents when installing a verified file. String-prefix validation alone cannot establish containment.

## Inventory and finalization

Use slash-separated paths and sort entries by ascending unsigned UTF-8 bytes of path. Represent every directory, including empty directories, as `{"kind":"directory","path":"batch"}`. A regular file adds `size` in bytes, `sha256` in lower-case hex and its verified `blob_id`. Omit the unnamed root. Example input inventory for a directory containing one empty file and one empty subdirectory

```json
[
  {"kind":"directory","path":"batch"},
  {"kind":"file","path":"batch/blank","size":0,"sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","blob_id":"853bf141-130f-4956-b3b7-b167fecbc20b"},
  {"kind":"directory","path":"batch/empty"}
]
```

The worker inventories outputs only after confirmed termination and any fetch step. Include declared regular files and directory trees that can be read safely and verified. Skip undeclared top-level outputs with an owner diagnostic. Exclude unsafe or unverifiable entries, retain valid independent entries and report the incomplete set. Verify inventory membership, blob purpose, lengths, checksums and access on the service. Enforce [transfer limits and recovery rules](../behaviour/transfers.md) at every boundary.

`complete` requires confirmed success, every required output of the declared kind and successful verification of every present declared entry. A missing optional output is acceptable. A missing required output or invalid declared entry yields `complete: false` even after a zero exit. A present declared entry omitted under the per-file or [aggregate output limits](../behaviour/transfers.md#apply-aggregate-output-limits) makes the result incomplete, including under an optional slot. The service accepts a worker's incomplete result with all required entries retained, since the worker records which entries were omitted on the host. A finalized result for a failed or cancelled run is incomplete, including an empty one. Keep the outcome, result completeness and local download state separate. After recovery closes, only a previously finalized inventory remains collectable.
