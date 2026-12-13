"""Track the exact submission across a lost reply using Slurm accounting."""

import datetime
import json
import os
import re
import subprocess
import tempfile
import uuid
from pathlib import Path


TERMINAL_FAILURE = {
    "BOOT_FAIL", "DEADLINE", "FAILED", "NODE_FAIL", "OUT_OF_MEMORY",
    "PREEMPTED", "REVOKED", "SPECIAL_EXIT", "TIMEOUT",
}


def retain(path, value):
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as handle:
        temporary = handle.name
        try:
            json.dump(value, handle)
            handle.flush()
            os.fsync(handle.fileno())
            os.link(temporary, path)
        finally:
            os.unlink(temporary)
    directory = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def read(path):
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return None


def query(args, *, record_start_failure=None):
    try:
        process = subprocess.Popen(
            args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env={**os.environ, "TZ": "UTC", "LC_ALL": "C", "SLURM_TIME_FORMAT": "standard"},
        )
    except OSError:
        if record_start_failure is not None:
            record_start_failure()
        return None

    with process:
        try:
            stdout, _ = process.communicate(timeout=8)
        except (OSError, subprocess.TimeoutExpired):
            process.kill()
            return None
    if process.returncode or len(stdout) > 1024 * 1024:
        return None
    try:
        return stdout.decode()
    except UnicodeDecodeError:
        return None


def submit(inputs, outputs):
    workspace = Path(os.environ["TOOL_RUN_DIR"])
    name = f"enumeray-{uuid.UUID(os.environ['TOOL_RUN_ID'])}"
    start = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(minutes=5)
    intent = {
        "name": name,
        "uid": str(os.getuid()),
        "start": start.strftime("%Y-%m-%dT%H:%M:%S"),
    }
    state = workspace / "state"
    # This exclusive, synced write makes repeating an uncertain launch impossible.
    retain(state / "slurm-intent.json", intent)

    def record_start_failure():
        retain(state / "slurm-start-failure.json", intent)

    reply = query([
        "sbatch", "--parsable", f"--job-name={name}",
        f"--chdir={workspace / 'work'}",
        f"--output={workspace / 'logs' / 'stdout'}",
        f"--error={workspace / 'logs' / 'stderr'}",
        "--open-mode=append", "--",
        str(Path(__file__).with_name("count.sbatch")), str(inputs), str(outputs),
    ], record_start_failure=record_start_failure)
    if reply is not None:
        match = re.fullmatch(r"([1-9][0-9]*)(?:;([A-Za-z0-9._-]+))?", reply.strip())
        if match:
            retain(state / "slurm-receipt.json", {"id": match[1], "cluster": match[2]})


def valid_cluster(text):
    return re.fullmatch(r"[A-Za-z0-9._-]{1,128}", text) and text.lower() != "all"


def rows(text, columns):
    if text is None:
        return None
    records = []
    for line in text.splitlines():
        if not line.strip():
            continue
        if line.startswith("CLUSTER: ") and valid_cluster(line[9:].strip()):
            continue
        fields = [field.strip() for field in line.split("|")]
        if len(fields) != columns:
            return None
        records.append(fields)
    return records


def identify(workspace):
    state = workspace / "state"
    intent = read(state / "slurm-intent.json")
    if intent is None or (state / "slurm-start-failure.json").exists():
        return intent, None
    saved = read(state / "slurm-handle.json")
    if saved is not None:
        return intent, saved
    # Search live work and accounting under the original UID and name. An empty
    # or ambiguous search has no authority to launch or cancel anything.
    queued = rows(query([
        "squeue", "--clusters=all", "--all", "--noheader",
        f"--user={intent['uid']}", f"--name={intent['name']}",
        "--Format=Cluster:128|,JobID:32|,Name:64|,UserID:32",
    ]), 4)
    accounted = rows(query([
        "sacct", "--clusters=all", "--noheader", "--parsable2", "--allocations",
        "--duplicates", f"--starttime={intent['start']}", f"--user={intent['uid']}",
        f"--name={intent['name']}", "--format=Cluster%128,JobIDRaw,JobName%64,UID",
    ]), 4)
    if queued is None or accounted is None:
        return intent, None
    candidates = set()
    for cluster, job, name, uid in queued + accounted:
        if not valid_cluster(cluster) or not re.fullmatch(r"[1-9][0-9]*", job):
            return intent, None
        if name != intent["name"] or uid != intent["uid"]:
            return intent, None
        candidates.add((cluster, job))
    if len(candidates) != 1:
        return intent, None
    cluster, job = candidates.pop()
    receipt = read(state / "slurm-receipt.json")
    if receipt is not None and (
        receipt["id"] != job or receipt["cluster"] not in (None, cluster)
    ):
        return intent, None
    handle = {"cluster": cluster, "id": job}
    try:
        retain(state / "slurm-handle.json", handle)
    except FileExistsError:
        if read(state / "slurm-handle.json") != handle:
            return intent, None
    return intent, handle


def live_state(intent, handle):
    evidence = rows(query([
        "squeue", "--noheader", "--all", "--states=all", f"--user={intent['uid']}",
        "--format=%i|%j|%U|%T", f"--clusters={handle['cluster']}",
    ]), 4)
    if evidence is None:
        return "unknown"
    matching = [(name, uid, state) for job, name, uid, state in evidence if job == handle["id"]]
    if not matching:
        return None
    if len(matching) != 1:
        return "unknown"
    name, uid, state = matching[0]
    if name != intent["name"] or uid != intent["uid"]:
        return "unknown"
    if state in {"PENDING", "CONFIGURING"}:
        return "queued"
    if state in {"RUNNING", "COMPLETING", "SUSPENDED", "RESIZING"}:
        return "running"
    if state in TERMINAL_FAILURE | {"CANCELLED", "COMPLETED"}:
        return None
    return "unknown"


def status(workspace):
    state = workspace / "state"
    failure = read(state / "slurm-start-failure.json")
    if failure is not None:
        if failure != read(state / "slurm-intent.json"):
            return "unknown"
        if (state / "slurm-receipt.json").exists() or (state / "slurm-handle.json").exists():
            return "unknown"
        return "failed"

    intent, handle = identify(workspace)
    if handle is None:
        return "unknown"
    active = live_state(intent, handle)
    if active is not None:
        return active
    cluster, job = handle["cluster"], handle["id"]
    accounted = rows(query([
        "sacct", f"--clusters={cluster}", "--noheader", "--parsable2", "--duplicates",
        f"--starttime={intent['start']}", f"--jobs={job}",
        "--format=JobIDRaw%64,JobName%64,UID,State%64,ExitCode,Start,End",
    ]), 7)
    if not accounted:
        return "unknown"
    records = {}
    for identifier, name, uid, state, exit_code, start, end in accounted:
        token = state.split(" ", 1)[0].rstrip("+")
        if token not in TERMINAL_FAILURE | {"CANCELLED", "COMPLETED"}:
            return "unknown"
        if identifier == job:
            if name != intent["name"] or uid != intent["uid"]:
                return "unknown"
        elif not re.fullmatch(re.escape(job) + r"\.(?:batch|extern|interactive|[0-9]+)", identifier) or uid not in ("", intent["uid"]):
            return "unknown"
        try:
            ended = datetime.datetime.fromisoformat(end)
            prepared_since = datetime.datetime.fromisoformat(intent["start"])
            started = datetime.datetime.fromisoformat(start) if start not in ("", "None", "Unknown") else None
        except ValueError:
            return "unknown"
        if ended < prepared_since or started is not None and not prepared_since <= started <= ended:
            return "unknown"
        record = token, exit_code, start, end
        if records.setdefault(identifier, record) != record:
            return "unknown"
    allocation = records.pop(job, None)
    if allocation is None or live_state(intent, handle) is not None:
        return "unknown"
    state, exit_code, _, _ = allocation
    if state == "CANCELLED":
        return "cancelled"
    if state in TERMINAL_FAILURE:
        return "failed"
    if state == "COMPLETED":
        if exit_code == "0:0" and all(step[:2] == ("COMPLETED", "0:0") for step in records.values()):
            return "succeeded"
        return "failed"
    return "unknown"


def cancel(workspace):
    intent, handle = identify(workspace)
    if handle is None or live_state(intent, handle) not in {"queued", "running"}:
        return False
    return query([
        "scancel", f"--clusters={handle['cluster']}",
        f"--name={intent['name']}", f"--user={intent['uid']}", handle["id"],
    ]) is not None
