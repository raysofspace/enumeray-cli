import hashlib
import sys
from pathlib import Path

batch = Path(sys.argv[1]) / "batch"
digests = Path(sys.argv[2]) / "digests"
digests.mkdir(exist_ok=True)
for path in batch.rglob("*"):
    destination = digests / path.relative_to(batch)
    if path.is_dir():
        destination.mkdir(parents=True, exist_ok=True)
    else:
        destination.parent.mkdir(parents=True, exist_ok=True)
        with path.open("rb") as source:
            checksum = hashlib.file_digest(source, "sha256").hexdigest()
        destination.write_text(checksum + "\n", encoding="ascii")
