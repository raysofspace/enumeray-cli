#!/usr/bin/env python3.12
"""Check the local reference programs and the Slurm reference wrapper."""

from contextlib import redirect_stderr
from io import StringIO
import json
import os
from pathlib import Path
import runpy
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid


EXAMPLES = Path(__file__).resolve().parents[1] / "spec" / "examples"
CASES = {
    "hello-world": (),
    "meter-readings": ("smoke", "default", "invalid-reading"),
    "image-processing": (),
    "directories": ("empty-directory",),
    "compiled": (),
    "long-running": ("cancel",),
    "recovery": ("fail",),
}


def inventory(root):
    if root.is_symlink() or not root.is_dir():
        raise ValueError(f"Expected a directory at {root}")
    entries = {}
    for path in root.rglob("*"):
        if path.is_symlink() or not (path.is_dir() or path.is_file()):
            raise ValueError(f"Unexpected output type at {path}")
        entries[path.relative_to(root)] = None if path.is_dir() else path.read_bytes()
    return entries


def stage_project(example, release):
    author = example / "author"
    release.mkdir()
    manifest = release / "publication.json"
    shutil.copyfile(author / manifest.name, manifest)
    publication = json.loads(manifest.read_text())
    if example.name == "compiled":
        if publication["source"] != ["count"]:
            raise ValueError("The compiled fixture must publish the count executable")
        subprocess.run(
            ["c++", "-std=c++17", "-O2", author / "count.cpp", "-o", "count"],
            cwd=release, stdin=subprocess.DEVNULL, check=True, timeout=60,
        )
    else:
        for name in publication["source"]:
            if Path(name).name != name or name in (".", ".."):
                raise ValueError(f"Expected a single filename in the local fixtures, got {name!r}")
            shutil.copy2(author / name, release / name)
    if "smoke_test" in publication:
        fixture = Path(publication["smoke_test"])
        if fixture.is_absolute() or ".." in fixture.parts:
            raise ValueError(f"Invalid smoke fixture location {fixture}")
        shutil.copytree(author / fixture, release / fixture)
    return publication


def execute(command, run, cancel):
    env = {
        "HOME": str(run),
        "PATH": os.defpath,
        "TOOL_RUN_ID": str(uuid.uuid4()),
        "TOOL_RUN_DIR": str(run),
        "TOOL_MODEL_DIR": str(run.parent / "release"),
    }
    stdout = run / "logs/stdout"
    stderr = run / "logs/stderr"
    with stdout.open("wb") as out, stderr.open("wb") as err, subprocess.Popen(
        command, cwd=run / "work", env=env, stdin=subprocess.DEVNULL,
        stdout=out, stderr=err, start_new_session=True,
    ) as process:
        try:
            if cancel:
                deadline = time.monotonic() + 10
                while process.poll() is None and not stdout.read_bytes().startswith(b"started\n"):
                    if time.monotonic() >= deadline:
                        raise TimeoutError("Missing initial progress record")
                    time.sleep(0.05)
                process.terminate()
            process.wait(timeout=15)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
    return process.returncode, stdout.read_bytes(), stderr.read_bytes()


class LocalExamples(unittest.TestCase):
    def test_examples(self):
        for name, variations in CASES.items():
            for case in ("sample", *variations):
                with self.subTest(example=name, case=case), tempfile.TemporaryDirectory() as root:
                    self.check_example(EXAMPLES / name, case, Path(root).resolve())
                    print(f"{name} ({case}) passed", flush=True)

    def test_meter_report_handoff(self):
        main = runpy.run_path(EXAMPLES / "chain-meter-report.py")["main"]
        report_bytes = (EXAMPLES / "meter-readings/expected/exceptions.csv").read_bytes()
        meter_share = "sh_0123456789abcdef0123456789abcdef"
        digest_share = "sh_92d03b4f20fc4b2396c3b319d255f1b3"

        for meter_exit in (0, 1):
            with self.subTest(meter_exit=meter_exit), tempfile.TemporaryDirectory() as root:
                workspace = Path(root).resolve()
                meter_workspace = workspace / "meter"
                digest_workspace = workspace / "digest"
                digest_workspace.mkdir()
                run_path = meter_workspace / "runs" / "collected report"
                report = run_path / "outputs" / "exceptions.csv"
                report.parent.mkdir(parents=True)
                report.write_bytes(report_bytes)

                def submit(command, **options):
                    self.assertIn("--wait", command)
                    self.assertIn("--require-success", command)
                    if "--json" in command:
                        self.assertEqual(command[2], meter_workspace)
                        self.assertIn(meter_share, command)
                        self.assertEqual(options["stdout"], subprocess.PIPE)
                        event = "error" if meter_exit else "result"
                        data = {"path": str(run_path)}
                        if meter_exit:
                            data["code"] = "success_required"
                        record = {"command": "submit", "event": event, "data": data}
                        return subprocess.CompletedProcess(command, meter_exit, json.dumps(record))

                    self.assertEqual(command[2], digest_workspace)
                    self.assertIn(digest_share, command)
                    inputs = Path(command[command.index("--inputs") + 1])
                    self.assertEqual(inputs.parent, digest_workspace)
                    self.assertEqual((inputs / "payload.txt").read_bytes(), report_bytes)
                    return subprocess.CompletedProcess(command, 0)

                arguments = [meter_share, str(meter_workspace), digest_share, str(digest_workspace)]
                diagnostics = StringIO()
                with patch("subprocess.run", side_effect=submit) as cli, redirect_stderr(diagnostics):
                    self.assertEqual(main(arguments), meter_exit)
                self.assertEqual(cli.call_count, 1 if meter_exit else 2)
                if meter_exit:
                    self.assertIn("success_required", diagnostics.getvalue())
                self.assertEqual(report.read_bytes(), report_bytes)
                self.assertEqual(list(digest_workspace.iterdir()), [])

    def test_slurm_submission_evidence(self):
        for command_available, expected in ((False, "failed"), (True, "unknown")):
            with self.subTest(command_available=command_available), tempfile.TemporaryDirectory() as root:
                root = Path(root).resolve()
                release = root / "release"
                stage_project(EXAMPLES / "slurm", release)
                run = root / "run"
                for directory in ("inputs", "work", "state", "outputs", "logs"):
                    (run / directory).mkdir(parents=True)
                commands = root / "commands"
                commands.mkdir()
                stubs = {"squeue": "exit 0\n", "sacct": "exit 0\n"}
                if command_available:
                    stubs["sbatch"] = (
                        "printf '%s\\n' attempt >> \"$TOOL_RUN_DIR/state/backend-attempts\"\n"
                        "exit 1\n"
                    )
                for name, body in stubs.items():
                    command = commands / name
                    command.write_text("#!/bin/sh\n" + body)
                    command.chmod(0o700)

                env = {
                    "HOME": str(run),
                    "PATH": str(commands),
                    "TOOL_RUN_ID": str(uuid.uuid4()),
                    "TOOL_RUN_DIR": str(run),
                    "TOOL_MODEL_DIR": str(release),
                }

                def invoke(script, *arguments, check=True):
                    return subprocess.run(
                        [sys.executable, "-B", release / script, *arguments],
                        cwd=run / "work", env=env, stdin=subprocess.DEVNULL,
                        capture_output=True, check=check, timeout=10,
                    )

                invoke("run", run / "inputs", run / "outputs")
                for _ in range(2):
                    self.assertEqual(json.loads(invoke("status", run).stdout), {"state": expected})
                duplicate = invoke("run", run / "inputs", run / "outputs", check=False)
                self.assertNotEqual(duplicate.returncode, 0)
                attempts = run / "state/backend-attempts"
                if command_available:
                    self.assertEqual(attempts.read_text(), "attempt\n")
                else:
                    self.assertFalse(attempts.exists())
                    receipt = run / "state/slurm-receipt.json"
                    receipt.write_text('{"id":"123","cluster":"fixture"}')
                    self.assertEqual(json.loads(invoke("status", run).stdout), {"state": "unknown"})

    def check_example(self, example, case, root):
        release = root / "release"
        publication = stage_project(example, release)
        self.assertNotIn("hooks", publication)
        self.assertIn(publication["entrypoint"], publication["source"])
        run = root / "run"
        for directory in ("work", "state", "outputs", "logs"):
            (run / directory).mkdir(parents=True)
        inputs = run / "inputs"
        if case == "smoke":
            fixture = release / publication["smoke_test"]
            shutil.copytree(fixture / "inputs", inputs)
            expected = inventory(fixture / "expected")
        else:
            shutil.copytree(example / "recipient/inputs", inputs)
            expected = inventory(example / "expected")

        parameters = inputs / "parameters.json"
        values = json.loads(parameters.read_text())
        exit_code = 0
        if case == "default":
            values = {}
            expected[Path("exceptions.csv")] = b"meter_id,kwh\nM-02,143\nM-03,110\n"
        elif case == "invalid-reading":
            with (inputs / "readings.csv").open("a", encoding="utf-8") as readings:
                readings.write("M-04,invalid\n")
            exit_code = 1
        elif case == "empty-directory":
            (inputs / "batch/nested/vacant").mkdir()
            expected[Path("digests/nested/vacant")] = None
        elif case == "fail":
            values["fail"] = True
            exit_code = 1
            del expected[Path("finished.txt")]
        elif case == "cancel":
            values["seconds"] = 90
            exit_code = -signal.SIGTERM
            del expected[Path("finished.txt")]

        for name, declaration in publication["inputs"]["parameters"]["properties"].items():
            if "default" in declaration:
                values.setdefault(name, declaration["default"])
        if case == "default":
            self.assertEqual(values["max_kwh"], 100)
        parameters.write_text(json.dumps(values, sort_keys=True, separators=(",", ":")))
        command = [release / publication["entrypoint"], inputs, run / "outputs"]
        if "runtime" in publication:
            self.assertEqual(publication["runtime"]["python"], "3.12")
            command = [sys.executable, "-IB", *command]
        code, stdout, stderr = execute(command, run, case == "cancel")
        self.assertEqual(code, exit_code, stderr)
        self.assertEqual(inventory(run / "outputs"), expected)
        if case == "fail":
            self.assertIn(b"Stopped after writing the digest", stderr)
        if example.name == "long-running" and case == "sample":
            self.assertEqual(stdout, b"started\n1/5\n2/5\n3/5\n4/5\n5/5\n")


if __name__ == "__main__":
    if sys.version_info[:2] != (3, 12):
        sys.exit("Run this verifier with python3.12 to match the reference manifests.")
    unittest.main()
