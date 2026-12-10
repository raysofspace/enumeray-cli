import json
from pathlib import Path
import stat
import unittest


class SlurmProjectTest(unittest.TestCase):
    def test_declared_project_can_be_shared_after_extraction(self):
        project = Path(__file__).resolve().parent
        publication = json.loads((project / "publication.json").read_text())
        for source in publication["source"]:
            self.assertTrue((project / source).is_file(), source)
        for executable in [publication["entrypoint"], *publication["hooks"].values()]:
            self.assertIn(executable, publication["source"])
            self.assertTrue((project / executable).stat().st_mode & stat.S_IXUSR, executable)
