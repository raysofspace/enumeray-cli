#!/usr/bin/env python3.12
"""Compare the seven local reference programs with their specified output trees."""

import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
import uuid


EXAMPLES = Path(__file__).resolve().parents[1] / "spec" / "examples"
CASES = {
    "hello-world": (),
    "meter-readings": ("smoke", "default"),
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
