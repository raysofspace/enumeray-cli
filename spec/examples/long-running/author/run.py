import json
import sys
import time
from pathlib import Path

source, target = map(Path, sys.argv[1:])
seconds = json.loads((source / "parameters.json").read_text())["seconds"]
(target / "started.txt").write_text("started\n")
print("started", flush=True)
for elapsed in range(1, seconds + 1):
    time.sleep(1)
    print(f"{elapsed}/{seconds}", flush=True)
(target / "finished.txt").write_text("finished\n")
