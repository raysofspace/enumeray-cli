"""Exercise a filesystem lifecycle against the disposable real Slurm cluster."""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path


def wait_for(check, description, seconds=60):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.3)
    raise AssertionError(f"timed out waiting for {description}")


def scenario(project, cancel):
    with (
        tempfile.TemporaryDirectory(dir="/srv/enumeray-jobs") as root,
        tempfile.TemporaryDirectory() as code,
    ):
        base = Path(root)
        source = Path(code) / "source"
        shutil.copytree(project, source)
        work = base / "workspace"
        for name in ("inputs", "outputs", "logs", "work", "state"):
            (work / name).mkdir(parents=True)
        (work / "inputs/data.txt").write_text("first\nsecond\n")
        script = source / "count.sbatch"
        script.write_text(script.read_text().replace(
            "set -eu\n", "set -eu\ntouch scheduler-started\n"
            "for n in $(seq 1 800); do\n"
            "    if [ -f continue ]; then break; fi\n"
            "    sleep 0.1\n"
            "done\n"
        ))
        env = {
            "PATH": "/usr/bin:/bin", "TOOL_RUN_ID": str(uuid.uuid4()),
            "TOOL_RUN_DIR": str(work), "TOOL_MODEL_DIR": str(source),
        }

        def invoke(program, *args, check=True):
            return subprocess.run(
                [str(source / program), *map(str, args)], cwd=work / "work",
                env=env, check=check, timeout=30, capture_output=True, text=True,
            )

        def observed():
            return json.loads(invoke("status", work).stdout)["state"]

        invoke("run", work / "inputs", work / "outputs")
        receipt = work / "state/slurm-receipt.json"
        original_job = json.loads(receipt.read_text())["id"]
        # Reproduce an acknowledgement lost after Slurm accepted the submission.
        receipt.unlink()
        wait_for(lambda: (work / "work/scheduler-started").exists(), "the original Slurm job")
        wait_for(lambda: observed() == "running", "accounting to confirm the running job")
        handle = work / "state/slurm-handle.json"
        assert json.loads(handle.read_text())["id"] == original_job
        duplicate = invoke("run", work / "inputs", work / "outputs", check=False)
        assert duplicate.returncode and "FileExistsError" in duplicate.stderr
        if cancel:
            invoke("cancel", work)
            wait_for(lambda: observed() == "cancelled", "Slurm to confirm cancellation")
            assert not (work / "outputs/count.txt").exists()
        else:
            (work / "work/continue").touch()
            wait_for(lambda: observed() == "succeeded", "Slurm to confirm completion")
            assert (work / "outputs/count.txt").read_bytes() == b"2\n"
            invoke("cancel", work, check=False)
            assert observed() == "succeeded", "late cancellation changed terminal evidence"


if __name__ == "__main__":
    fixture = Path(sys.argv[1])
    scenario(fixture, cancel=False)
    scenario(fixture, cancel=True)
    print("Real Slurm recovered the exact jobs after lost receipts, blocked launch replay, and confirmed both terminal outcomes.")
