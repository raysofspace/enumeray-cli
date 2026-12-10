import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest


class MeterTest(unittest.TestCase):
    def test_published_sample(self):
        project = Path(__file__).resolve().parent
        sample = project / "examples" / "smoke"
        with TemporaryDirectory() as output:
            subprocess.run(
                [sys.executable, str(project / "run.py"), str(sample / "inputs"), output],
                check=True,
            )
            self.assertEqual(
                (Path(output) / "exceptions.csv").read_bytes(),
                (sample / "expected" / "exceptions.csv").read_bytes(),
            )
