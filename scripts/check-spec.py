#!/usr/bin/env python3
"""Check the public specification and fixtures offline, without executing example code."""

import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path
from urllib.parse import quote, unquote, urlsplit

import yaml
from jsonschema import Draft202012Validator as Validator, FormatChecker
from openapi_spec_validator import validate as validate_openapi
from referencing import Registry
from referencing.jsonschema import DRAFT202012

ROOT = Path(__file__).resolve().parents[1]
SPEC = ROOT / "spec"
INTERFACES = SPEC / "interfaces"
API = INTERFACES / "openapi.yaml"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique_pairs(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f"Duplicate key {key!r}")
        result[key] = value
    return result


class UniqueLoader(yaml.SafeLoader):
    def construct_mapping(self, node, deep=False):
        return unique_pairs(self.construct_pairs(node, deep=deep))


def reject_constant(token):
    raise ValueError(f"Invalid JSON number {token}")


def parse_json(text):
    return json.loads(text, object_pairs_hook=unique_pairs, parse_constant=reject_constant)


def read_json(path):
    try:
        return parse_json(path.read_text(encoding="utf-8"))
    except ValueError as exc:
        raise ValueError(f"{path}: {exc}") from exc


FENCE = r"^ {0,3}(?P<fence>`{3,}|~{3,})[^\n]*\n.*?^ {0,3}(?P=fence)[ \t]*$"
MARKDOWN = re.compile(FENCE + r"|\[[^\]]+\]\((?P<link>[^)\n]+)\)", re.M | re.S)
PUBLIC_REPO = "/raysofspace/enumeray-cli"
PUBLIC_LINK = re.compile(PUBLIC_REPO + r"/(?:blob|tree)/[^/]+(?:/(.+))?")


def link_target(source, url, cli_pin):
    if not url.scheme and not url.netloc:
        return (source.parent / unquote(url.path)).resolve() if url.path else source
    if cli_pin and url.netloc == "github.com":
        match = PUBLIC_LINK.fullmatch(unquote(url.path))
        if match:
            target = (ROOT / (match[1] or "")).resolve()
            require(target.is_relative_to(ROOT), f"Invalid public link in {source}: {url.geturl()}")
            return target
    return None


def pinned_url(target, fragment, cli_pin):
    kind = "tree" if target.is_dir() else "blob"
    path = "" if target == ROOT else "/" + quote(target.relative_to(ROOT).as_posix())
    anchor = f"#{fragment}" if fragment else ""
    return f"https://github.com{PUBLIC_REPO}/{kind}/{cli_pin}{path}{anchor}"


def replace_link(match, link):
    start, end = match.span("link")
    return match[0][:start - match.start()] + link + match[0][end - match.start():]


def check_links(root, *, cli_pin=None, public_links=None, update=False):
    spec_files = set((root / "spec").rglob("*.md"))
    files = set(root.glob("*.md")) | spec_files
    archive = root / "archive/README.md"
    if archive.is_file():
        files.add(archive)
    links = dict(public_links or {})
    changes = {}
    for source in sorted(files):
        outgoing = links[source] = set()

        def rewrite(match):
            link = match["link"]
            if link is None:
                return match[0]
            url = urlsplit(link)
            target = link_target(source, url, cli_pin)
            if target is None:
                return match[0]
            error = f"{source.relative_to(root)} has a broken link to {link}"
            require(target.is_relative_to(root) and target.exists(), error)
            if url.fragment:
                require(target.is_file(), error)
                prose = re.sub(FENCE, "", target.read_text(), flags=re.M | re.S)
                headings = re.findall(r"^#{1,6} (.+)$", prose, re.M)
                anchors = {re.sub(r"[^\w -]", "", h.lower()).replace(" ", "-") for h in headings}
                anchors.update(re.findall(r'<a\b[^>]*\b(?:id|name)="([^"]+)"', prose, re.I))
                require(unquote(url.fragment) in anchors, error)
            outgoing.add(target)
            if cli_pin and target.is_relative_to(ROOT):
                pinned = pinned_url(target, url.fragment, cli_pin)
                require(update or pinned == link,
                        f"{source.relative_to(root)} should link to the CLI pin: {pinned}")
                return replace_link(match, pinned)
            return match[0]

        original = source.read_text()
        revised = MARKDOWN.sub(rewrite, original)
        if revised != original:
            changes[source] = revised

    reachable = set()
    pending = [root / "spec/README.md"]
    while pending:
        source = pending.pop()
        if source not in reachable:
            reachable.add(source)
            pending.extend(links.get(source, ()))
    required = spec_files | (set(SPEC.rglob("*.md")) if cli_pin else set())
    missing = ", ".join(str(source.relative_to(root)) for source in sorted(required - reachable))
    require(not missing, f"Specification pages unreachable from spec/README.md: {missing}")
    for source, revised in changes.items():
        source.write_text(revised)
    if update:
        print(f"Updated pinned CLI links in {len(changes)} files")
    print(f"Checked links and reachability for {len(required)} specification pages")
    return links


def git_output(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args])


def git_revision(repo, ref):
    return git_output(repo, "rev-parse", "--verify", "--end-of-options", ref).decode().strip()


def repin_spec_links(source, approved_pin, candidate_pin):
    prefix = re.compile(
        rf"^(https://github\.com{PUBLIC_REPO}/(?:blob|tree)/){approved_pin}(?=[/#]|$)"
    )

    def rewrite(match):
        link = match["link"]
        if link is None:
            return match[0]
        return replace_link(match, prefix.sub(rf"\g<1>{candidate_pin}", link))

    return MARKDOWN.sub(rewrite, source)


def check_service_spec_freeze(repo, approved, candidate, approved_pin, candidate_pin):
    changes = git_output(
        repo, "diff", "--raw", "--no-abbrev", "--no-renames", "--ignore-submodules=none",
        "-z", approved, candidate, "--", "spec/",
    )
    entries = iter(changes.split(b"\0")[:-1])
    for change, path in zip(entries, entries, strict=True):
        old_mode, new_mode, old_blob, new_blob, status = change[1:].split()
        error = f"Service specification changed beyond generated pin links: {path.decode(errors='replace')}"
        require(
            status == b"M" and old_mode == new_mode and old_mode in {b"100644", b"100755"}
            and path.endswith(b".md"),
            error,
        )
        source = git_output(repo, "cat-file", "blob", old_blob.decode()).decode()
        expected = repin_spec_links(source, approved_pin, candidate_pin).encode()
        require(git_output(repo, "cat-file", "blob", new_blob.decode()) == expected, error)


def check_spec_freeze(approved_ref, public, companion=None):
    approved = git_revision(companion or public, f"{approved_ref}^{{commit}}")
    approved_pin = git_revision(companion, f"{approved}:cli") if companion else approved
    candidate_pin = git_revision(public, "HEAD")
    require(
        not git_output(public, "status", "--porcelain", "--untracked-files=all", "--", "spec/"),
        "Use a clean public specification checkout for spec-freeze",
    )
    require(
        git_revision(public, f"{approved_pin}:spec")
        == git_revision(public, f"{candidate_pin}:spec"),
        f"Public specification differs from approved revision {approved_pin}",
    )
    print(f"Public spec at {candidate_pin} matches approved revision {approved_pin}")

    if companion:
        candidate = git_revision(companion, "HEAD")
        require(
            git_revision(companion, f"{candidate}:cli")
            == git_revision(companion, ":cli") == candidate_pin,
            "Commit the service candidate with the checked-out CLI pin before running spec-freeze",
        )
        require(
            not git_output(companion, "status", "--porcelain", "--untracked-files=all", "--", "spec/"),
            "Use a clean service specification checkout for spec-freeze",
        )
        check_service_spec_freeze(companion, approved, candidate, approved_pin, candidate_pin)
        print(f"Service spec at {candidate} matches approved revision {approved} after pin updates")


def check_features():
    catalogue = (SPEC / "FEATURES.md").read_text()
    acceptance = (SPEC / "verification/acceptance.md").read_text()
    rows = re.findall(r"^\| ([A-Z]+-\d+) \| (.+?) \| (.+?) \| (.+?) \|$", catalogue, re.M)
    cases = re.findall(r"^#### ([A-Z]+-\d+)$", acceptance, re.M)
    ids = {feature for feature, *_ in rows}
    require(ids and len(rows) == len(ids), "Missing or duplicate feature IDs")
    require(len(cases) == len(ids) and set(cases) == ids, "Feature and acceptance IDs differ")
    require(f"**{len(ids)} capabilities**" in catalogue, "Incorrect feature count")
    for feature, contract, case, status in rows:
        require(case == f"[Case](verification/acceptance.md#{feature.lower()})", feature)
        require(status in {"Proposed", "Specified", "Implemented", "Verified", "Deferred", "Retired"},
                f"{feature} has unknown status {status}")
        title = contract.replace("](", "](../")
        heading = f"#### {feature}\n\n**{title}**\n\n"
        require(heading in acceptance, f"{feature} links to different contracts")
        body = acceptance.split(heading)[1].split("\n#")[0]
        require(body.strip() and not body.startswith("#"), f"Empty case for {feature}")
    print(f"Checked public links and {len(ids)} feature/acceptance pairs")


def references(node):
    if isinstance(node, dict):
        if "$ref" in node:
            yield node["$ref"]
        for child in node.values():
            yield from references(child)
    elif isinstance(node, list):
        for child in node:
            yield from references(child)


def contracts():
    api = yaml.load(API.read_text(), Loader=UniqueLoader)
    schemas = {p: read_json(p) for p in (INTERFACES / "schemas").glob("*.schema.json")}
    documents = {API: api, **schemas}
    registry = Registry().with_resources(
        (path.as_uri(), DRAFT202012.create_resource(doc)) for path, doc in documents.items()
    )
    # Resolve every reference locally before passing the document to OpenAPI tooling.
    for path, doc in documents.items():
        resolver = registry.resolver(path.as_uri())
        for ref in references(doc):
            resolver.lookup(ref)
    validate_openapi(api, base_uri=API.as_uri())

    methods = {"get", "put", "post", "delete", "patch", "head", "options", "trace"}
    operations = {}
    for route, item in api["paths"].items():
        for method in methods.intersection(item):
            operation = item[method]
            name = operation["operationId"]
            require(name and name not in operations, f"Duplicate or empty operationId {name}")
            require(operation["security"] and all(operation["security"]), f"Missing auth on {name}")
            operations[name] = f"{method.upper()} {route}"
    guide = (INTERFACES / "api.md").read_text()
    for signature in operations.values():
        require(f"`{signature}`" in guide, f"HTTP reference omits {signature}")

    def validator(uri):
        return Validator({"$ref": uri}, registry=registry, format_checker=FormatChecker())

    for schema in schemas.values():
        Validator.check_schema(schema)
    components = api["components"]["schemas"]
    for name, schema in components.items():
        Validator.check_schema(schema)
        for example in schema.get("examples", []):
            validator(f"{API.as_uri()}#/components/schemas/{name}").validate(example)
    lease_request = validator(f"{API.as_uri()}#/components/schemas/LeaseRequest")
    acquisition = components["LeaseRequest"]["examples"][0]
    version_id = components["Description"]["examples"][0]["version_id"]
    lease_request.validate(dict(acquisition, ready=False, ready_versions=[]))
    for invalid in (
        dict(acquisition, ready=True),
        {"lease_id": acquisition["lease_id"], "ready_versions": []},
        dict(acquisition, ready_versions=[version_id]),
        dict(acquisition, ready=True, ready_versions=[version_id, version_id]),
        dict(acquisition, ready=True, ready_versions=[version_id], draining=True),
        dict(acquisition, ready_versions=[], max_queued=5),
    ):
        require(not lease_request.is_valid(invalid),
                "Lease request accepted an invalid readiness update")
    activation_schema = validator(f"{API.as_uri()}#/components/schemas/Activation")
    first_activation, later_activation = components["Activation"]["examples"]
    activation_schema.validate(dict(later_activation, open_admission=True))
    require(not activation_schema.is_valid(dict(first_activation, open_admission=True)),
            "Activation schema accepted opening admission on first publication")
    require(not activation_schema.is_valid(dict(later_activation, open_admission=False)),
            "Activation schema accepted an explicit false admission flag")
    for field in ("max_input_bytes", "max_output_bytes"):
        for cap in (None, 0, 52428800, 2**40):
            lease_request.validate(dict(acquisition, **{field: cap}))
        for cap in (-1, 0.5, True, "50MiB", 2**40 + 1):
            require(not lease_request.is_valid(dict(acquisition, **{field: cap})),
                    f"Lease request schema accepted invalid {field} value {cap!r}")
        for incompatible in ({"ready": True}, {"draining": True}):
            renewal = dict(acquisition, **{field: 52428800}, **incompatible)
            require(not lease_request.is_valid(renewal),
                    f"Lease request schema accepted {field} outside acquisition")
    candidate_schema = validator(f"{API.as_uri()}#/components/schemas/Candidate")
    description = components["Description"]["examples"][0]
    candidate = {field: description[field] for field in ("description", "inputs", "outputs", "can_cancel")}
    candidate.update(smoke_test=False, digest="0" * 64, execution_budget_seconds=7200)
    candidate_schema.validate(candidate)
    require(not candidate_schema.is_valid(dict(candidate, can_cancel=False)),
            "Candidate schema accepted an execution budget without cancellation support")
    candidate_schema.validate(dict(candidate, can_cancel=False, execution_budget_seconds=None))
    report_schema = validator(f"{API.as_uri()}#/components/schemas/ExecutionReport")
    report = dict(revision=1, state="running", started_at=None, finished_at=None)
    report_schema.validate(report)
    report_schema.validate(dict(report, budget_expired=True))
    require(not report_schema.is_valid(dict(report, budget_expired=False)),
            "Execution report accepted an explicit false budget expiry")
    print(f"Checked {len(operations)} operations, {len(components)} API schemas and local references")
    return {path.name: validator(path.as_uri()) for path in schemas}, components


def check_projects(validators):
    manifests = sorted((SPEC / "examples").glob("*/author/publication.json"))
    guide = (SPEC / "examples/README.md").read_text()
    documented = set(re.findall(r"\]\(([\w-]+)/author/publication\.json\)", guide))
    require(documented and documented == {p.parents[1].name for p in manifests},
            "The example guide and publication directories disagree")
    for manifest in manifests:
        project = read_json(manifest)
        validators["publication.schema.json"].validate(project)
        contract = project["inputs"]["parameters"]
        Validator.check_schema(contract)
        require(set(contract.get("required", [])) <= contract["properties"].keys(), manifest)
        values = {}
        for name, prop in contract["properties"].items():
            if "default" in prop:
                Validator(prop).validate(prop["default"])
                values[name] = prop["default"]
        case = manifest.parents[1]
        inputs = case / "recipient/inputs"
        raw = read_json(inputs / "parameters.json")
        require(isinstance(raw, dict), f"Invalid parameter object in {inputs}")
        values.update(raw)
        Validator(contract).validate(values)
        for directory, slots in ((inputs, project["inputs"]["files"]),
                                 (case / "expected", project["outputs"])):
            names = {path.name for path in directory.iterdir()}
            if directory == inputs:
                names.discard("parameters.json")
            require(names <= slots.keys(), f"Undeclared entries in {directory}")
            for name, slot in slots.items():
                if name in names or slot.get("required", True):
                    path = directory / name
                    is_dir = slot.get("kind") == "directory"
                    require(path.is_dir() if is_dir else path.is_file(), f"Invalid slot {path}")
    print(f"Checked {len(manifests)} publications, parameter defaults and example slots")


def check_meter(validators, components):
    case = SPEC / "examples/meter-readings"
    publication = read_json(case / "author/publication.json")
    publication_schema = validators["publication.schema.json"]
    for seconds in (1, 120, 300, 4294967295):
        publication_schema.validate(dict(publication, smoke_test_timeout_seconds=seconds))
    for seconds in (None, False, "300", -1, 0, 0.5, 4294967296):
        invalid_timeout = dict(publication, smoke_test_timeout_seconds=seconds)
        require(not publication_schema.is_valid(invalid_timeout),
                f"Publication schema accepted invalid smoke trial timeout {seconds!r}")
    publication_schema.validate(dict(publication, execution_budget_seconds=7200))
    for seconds in (None, 0, -1, 0.5, 4294967296):
        invalid_budget = dict(publication, execution_budget_seconds=seconds)
        require(not publication_schema.is_valid(invalid_budget),
                f"Publication schema accepted invalid execution budget {seconds!r}")
    external = dict(publication, execution_budget_seconds=7200, hooks={"status": "status"})
    require(not publication_schema.is_valid(external),
            "Publication schema accepted an execution budget without a cancel hook")
    publication_schema.validate(dict(external, hooks={"status": "status", "cancel": "cancel"}))
    without_fixture = {key: value for key, value in publication.items() if key != "smoke_test"}
    publication_schema.validate(without_fixture)
    require(not publication_schema.is_valid(dict(without_fixture, smoke_test_timeout_seconds=300)),
            "Publication schema accepted a smoke trial timeout without a fixture")
    smoke = case / "author" / publication["smoke_test"]
    inputs = case / "recipient/inputs"
    record = read_json(SPEC / "verification/meter-run.json")
    schema = validators["run.schema.json"]
    schema.validate(record)
    prepared = dict(record, phase="prepared", receipt=None, observation=None, collection="absent")
    frozen = dict(prepared, phase="frozen", request=None)
    schema.validate(prepared)
    schema.validate(frozen)
    for malformed in (dict(frozen, request=record["request"]), dict(prepared, collection="verified"),
                      dict(record, receipt=None), dict(record, observation=None)):
        require(not schema.is_valid(malformed), "Run schema accepted an inconsistent phase")

    for key, name in (("request", "Submission"), ("receipt", "Receipt"), ("observation", "Run")):
        require(record[key] in components[name]["examples"], f"Meter {name} example drift")
        for field in ("version_id", "share"):
            require(record[key][field] == record[field], f"Meter {key} has a different {field}")
    for key in ("run_id", "accepted_at"):
        require(record["observation"][key] == record["receipt"][key], f"Meter {key} mismatch")

    observation = record["observation"]
    missing_output_limit = dict(observation)
    del missing_output_limit["max_output_bytes"]
    require(not schema.is_valid(dict(record, observation=missing_output_limit)),
            "Run record accepted a missing output byte limit")
    initial = dict(observation, observation_revision=0, state="queued", started_at=None,
                   finished_at=None, logs_closed=False, expires_at=None, result=None)
    schema.validate(dict(record, observation=initial, collection="absent"))
    recovery = {"reason": "execution_or_delivery", "deadline": "2027-01-10T09:00:07Z", "closed_at": None}
    stalled = dict(initial, state="unknown", observation_revision=2, recovery=recovery)
    schema.validate(dict(record, observation=stalled, collection="absent"))
    closed = dict(stalled, observation_revision=3, expires_at="2027-02-09T09:00:07Z",
                  recovery=dict(recovery, closed_at=recovery["deadline"]))
    schema.validate(dict(record, observation=closed, collection="absent"))
    waiting_window = dict(recovery, reason="worker_unavailable")
    waiting = dict(initial, observation_revision=1, recovery=waiting_window)
    schema.validate(dict(record, observation=waiting, collection="absent"))
    cancelled = dict(waiting, observation_revision=2, state="cancelled", cancellation="confirmed",
                     finished_at=waiting_window["deadline"], expires_at="2027-02-09T09:00:07Z",
                     logs_closed=True, result={"complete": False, "entries": []},
                     recovery=dict(waiting_window, closed_at=waiting_window["deadline"]))
    schema.validate(dict(record, observation=cancelled, collection="verified"))
    bad_windows = (
        {"reason": recovery["reason"], "deadline": recovery["deadline"]},
        {"deadline": recovery["deadline"], "closed_at": None},
        dict(recovery, reason="unspecified"),
    )
    for window in bad_windows:
        require(not schema.is_valid(dict(record, observation=dict(stalled, recovery=window), collection="absent")),
                "Run schema accepted a recovery window with a missing or invalid reason or closure state")
    missing_revision = dict(observation)
    del missing_revision["observation_revision"]
    require(not schema.is_valid(dict(record, observation=missing_revision)),
            "Run schema accepted an observation without a revision")
    for invalid in (None, -1, 0.5, "4", True, 9007199254740992):
        malformed = dict(observation, observation_revision=invalid)
        require(not schema.is_valid(dict(record, observation=malformed)),
                f"Run schema accepted an invalid observation revision {invalid!r}")

    guide = (INTERFACES / "api.md").read_text().split("## Meter exchange", 1)[1]
    blocks = re.findall(r"^```json\n(.*?)^```", guide, re.S | re.M)
    examples = [parse_json(block) for block in blocks]
    require(record["request"] in examples and record["receipt"] in examples,
            "HTTP meter exchange differs from the reference run")
    require(record["idempotency_key"] in guide, "Meter exchange has a different retry key")

    params = read_json(inputs / "parameters.json")
    require(params == record["parameters"] == record["request"]["parameters"] == {"max_kwh": 120},
            "Unexpected meter threshold")
    contract = publication["inputs"]["parameters"]
    require(contract["properties"]["max_kwh"]["default"] == 100, "Unexpected meter default")
    require(not validators["publication.schema.json"].is_valid(dict(publication, entrypoint="../run")),
            "Publication schema accepted a path outside the project")
    for invalid in ({"max_kwh": -1}, {"max_kwh": "120"}, {"unknown": True}):
        require(not Validator(contract).is_valid(invalid), f"Meter declaration accepted {invalid}")
    require((case / "expected/exceptions.csv").read_bytes() == b"meter_id,kwh\nM-02,143\n",
            "The 120 kWh report must contain only M-02,143")
    for fixture, source in ((smoke / "inputs", inputs), (smoke / "expected", case / "expected")):
        require({p.name for p in fixture.iterdir()} == {p.name for p in source.iterdir()},
                f"Trial inventory differs at {fixture}")
        for path in source.iterdir():
            require(path.read_bytes() == (fixture / path.name).read_bytes(), f"Trial differs at {path}")

    def file_entry(path):
        content = path.read_bytes()
        return dict(kind="file", path=path.name, size=len(content),
                    sha256=hashlib.sha256(content).hexdigest())

    require(record["inputs"] == [file_entry(inputs / "readings.csv")], "Meter snapshot drift")
    recovered_schema = validators["recovered-result.schema.json"]
    accepted_inputs = components["AcceptedInputs"]["examples"][0]
    require(accepted_inputs == {
        "run_id": observation["run_id"],
        "version_id": observation["version_id"],
        "parameters": record["parameters"],
        "inputs": record["inputs"],
    }, "Accepted input metadata differs from the meter submission")
    recovered_fields = ("schema_version", "service", "user_id", "parameters", "inputs", "observation")
    recovered = {key: record[key] for key in recovered_fields}
    recovered_schema.validate(recovered)
    recovered_schema.validate(dict(recovered, parameters={}, inputs=[]))
    for field in ("parameters", "inputs"):
        incomplete = {key: value for key, value in recovered.items() if key != field}
        require(not recovered_schema.is_valid(incomplete),
                f"Recovered result accepted missing {field}")
    require(not recovered_schema.is_valid(dict(recovered, inputs=record["request"]["entries"])),
            "Recovered input metadata accepted blob IDs")
    require(observation["description"] == publication["description"],
            "Meter run description differs from the pinned publication")
    empty_description = dict(observation, description="")
    schema.validate(dict(record, observation=empty_description))
    recovered_schema.validate(dict(recovered, observation=empty_description))
    without_description = dict(observation)
    del without_description["description"]
    for invalid in (without_description, dict(observation, description=None),
                    dict(observation, description="d" * 4097)):
        require(not schema.is_valid(dict(record, observation=invalid)),
                "Run record accepted a missing or invalid publication description")
        require(not recovered_schema.is_valid(dict(recovered, observation=invalid)),
                "Recovered result accepted a missing or invalid publication description")
    require(not schema.is_valid(dict(record, request=dict(record["request"], description="injected"))),
            "Submission schema accepted caller-supplied publication description")
    without_publisher = {key: value for key, value in observation.items() if key != "publisher"}
    publisher = observation["publisher"]
    invalid_publisher_observations = (
        without_publisher,
        dict(observation, publisher=dict(publisher, user_id="invalid-uuid")),
        dict(observation, publisher=dict(publisher, email="invalid-email")),
    )
    for invalid in invalid_publisher_observations:
        require(not schema.is_valid(dict(record, observation=invalid)),
                "Run record accepted a missing or invalid publisher")
        require(not recovered_schema.is_valid(dict(recovered, observation=invalid)),
                "Recovered result accepted a missing or invalid publisher")
    require(not schema.is_valid(dict(record, request=dict(record["request"], publisher=publisher))),
            "Submission schema accepted caller-supplied publisher identity")
    pending = dict(recovered["observation"], result=None)
    require(not recovered_schema.is_valid(dict(recovered, observation=pending)),
            "A pending run qualified as a recovered result record")
    require(not recovered_schema.is_valid(dict(recovered, receipt=record["receipt"])),
            "A recovered result record accepted local submission metadata")

    result = record["observation"]["result"]
    require(result["complete"] and record["collection"] == "verified", "Incomplete meter result")
    for entries, path in ((record["request"]["entries"], inputs / "readings.csv"),
                          (result["entries"], case / "expected/exceptions.csv")):
        entry, = entries
        require(entry == dict(file_entry(path), blob_id=entry["blob_id"]), f"Digest drift for {path}")
    print("Checked meter files, trial, request, receipt, outcome and invalid records")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--links-root", type=Path, help="Also check a companion specification tree")
    parser.add_argument("--update-companion-links", action="store_true",
                        help="Rewrite companion links to its staged CLI pin")
    parser.add_argument("--spec-freeze-base", help="Compare the committed specs with an approved base")
    args = parser.parse_args()
    if args.update_companion_links and args.links_root is None:
        parser.error("--update-companion-links requires --links-root")
    if args.update_companion_links and args.spec_freeze_base is not None:
        parser.error("Regenerate links separately before checking spec-freeze")

    companion = args.links_root.resolve() if args.links_root else None
    if companion:
        require(companion / "cli" == ROOT, "Use the companion's pinned CLI checkout")
    if args.spec_freeze_base is not None:
        check_spec_freeze(args.spec_freeze_base, ROOT, companion)

    public_links = check_links(ROOT)
    if companion:
        cli_pin = git_revision(companion, ":cli")
        head = git_revision(ROOT, "HEAD")
        require(cli_pin == head, f"Expected staged CLI pin {cli_pin}, got {head}")
        status = git_output(ROOT, "status", "--porcelain", "--untracked-files=all")
        require(not status, "Check links with a clean copy of the staged CLI pin")
        check_links(companion, cli_pin=cli_pin, public_links=public_links,
                    update=args.update_companion_links)
    check_features()
    validators, components = contracts()
    check_projects(validators)
    check_meter(validators, components)
