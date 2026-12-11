import hashlib
import json
import os
import sys
from pathlib import Path

source, target = map(Path, sys.argv[1:])
print(f"processing {os.environ['TOOL_RUN_ID']}", flush=True)
with (source / "payload.txt").open("rb") as payload:
    checksum = hashlib.file_digest(payload, "sha256").hexdigest()
(target / "digest.txt").write_text(checksum + "\n", encoding="ascii")
if json.loads((source / "parameters.json").read_text())["fail"]:
    raise SystemExit("Stopped after writing the digest")
(target / "finished.txt").write_text("finished\n")
