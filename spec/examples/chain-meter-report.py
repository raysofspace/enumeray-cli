"""Submit a verified meter report to a second publisher."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("meter_share")
    parser.add_argument("meter_workspace", type=Path)
    parser.add_argument("digest_share")
    parser.add_argument("digest_workspace", type=Path)
    arguments = parser.parse_args(argv)
    meter_workspace = arguments.meter_workspace.resolve(strict=True)
    digest_workspace = arguments.digest_workspace.resolve(strict=True)

    meter = subprocess.run(
        [
            "enumeray", "-C", meter_workspace, "--json", "submit", arguments.meter_share,
            "--set", "max_kwh=120", "--wait", "--require-success",
        ],
        stdout=subprocess.PIPE,
        encoding="utf-8",
        check=False,
    )
    if meter.returncode:
        # Keep the CLI's structured failure and the path to any collected files.
        sys.stderr.write(meter.stdout)
        return meter.returncode

    run_path = Path(json.loads(meter.stdout)["data"]["path"])
    report = run_path / "outputs" / "exceptions.csv"
    print(f"Verified meter report at {report}", file=sys.stderr)
    with tempfile.TemporaryDirectory(prefix="meter-report-", dir=digest_workspace) as directory:
        inputs = Path(directory)
        shutil.copyfile(report, inputs / "payload.txt")
        digest = subprocess.run(
            [
                "enumeray", "-C", digest_workspace, "submit", arguments.digest_share,
                "--inputs", inputs, "--wait", "--require-success",
            ],
            check=False,
        )
    return digest.returncode


if __name__ == "__main__":
    sys.exit(main())
