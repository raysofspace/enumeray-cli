"""Regression tests for the generated-link exception and approved spec checks."""

import io
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from runpy import run_path
from tempfile import TemporaryDirectory

checker = run_path(str(Path(__file__).with_name("check-spec.py")))
git = checker["git_output"]
revision = checker["git_revision"]
check_spec_freeze = checker["check_spec_freeze"]


def commit(repo, *paths):
    git(repo, "add", "--", *paths)
    git(
        repo, "-c", "user.name=Spec Freeze Test", "-c", "user.email=spec-test@example.invalid",
        "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Fixture",
    )
    return revision(repo, "HEAD")


class SpecFreezeTests(unittest.TestCase):
    def setUp(self):
        self.service = Path(self.enterContext(TemporaryDirectory()))
        self.public = self.service / "cli"
        self.service_spec = self.service / "spec/README.md"
        self.public_spec = self.public / "spec/README.md"
        for repo in (self.service, self.public):
            (repo / "spec").mkdir(parents=True)
            git(repo, "init", "-q")

        self.public_spec.write_text("# Accepted\n")
        self.approved_pin = commit(self.public, "spec")
        self.approved_text = (
            f"[Public case](https://github.com/raysofspace/enumeray-cli/blob/"
            f"{self.approved_pin}/spec/README.md#accepted)\n"
            f"[Public directory](https://github.com/raysofspace/enumeray-cli/tree/"
            f"{self.approved_pin}/spec)\n\n"
            f"Record {self.approved_pin} as the starting revision.\n"
        )
        self.service_spec.write_text(self.approved_text)
        self.stage_pin(self.approved_pin)
        self.approved_service = commit(self.service, "spec")

    def stage_pin(self, pin):
        git(self.service, "update-index", "--add", "--cacheinfo", f"160000,{pin},cli")

    def public_implementation_commit(self):
        (self.public / "README.md").write_text("Implementation fixture.\n")
        return commit(self.public, "README.md")

    def service_candidate(self, pin, text):
        self.stage_pin(pin)
        self.service_spec.write_text(text)
        commit(self.service, "spec")

    def check_pair(self):
        with redirect_stdout(io.StringIO()):
            check_spec_freeze(self.approved_service, self.public, self.service)

    def test_accepts_generated_pin_updates(self):
        self.check_pair()
        pin = self.public_implementation_commit()
        text = self.approved_text.replace(f"/{self.approved_pin}/", f"/{pin}/")
        self.service_candidate(pin, text)
        self.check_pair()

    def test_rejects_service_spec_edits_beyond_pin_updates(self):
        pin = self.public_implementation_commit()
        text = self.approved_text.replace(f"/{self.approved_pin}/", f"/{pin}/")
        for old, new in (
            ("#accepted", "#different"),
            ("/spec/README.md", "/spec/another.md"),
            ("[Public case]", "[Changed label]"),
            (f"Record {self.approved_pin}", f"Record {pin}"),
        ):
            with self.subTest(changed=old):
                self.service_candidate(pin, text.replace(old, new))
                with self.assertRaisesRegex(ValueError, "changed beyond generated pin links"):
                    self.check_pair()

    def test_rejects_added_service_spec_file(self):
        (self.service / "spec/new.md").write_text("# Added contract\n")
        commit(self.service, "spec")
        with self.assertRaisesRegex(ValueError, "changed beyond generated pin links"):
            self.check_pair()

    def test_rejects_public_spec_changes(self):
        self.public_spec.write_text("# Changed contract\n")
        pin = commit(self.public, "spec")
        self.service_candidate(pin, self.approved_text.replace(f"/{self.approved_pin}/", f"/{pin}/"))
        with self.assertRaisesRegex(ValueError, "Public specification differs"):
            self.check_pair()
        with self.assertRaisesRegex(ValueError, "Public specification differs"):
            check_spec_freeze(self.approved_pin, self.public)

    def test_rejects_uncommitted_service_pin(self):
        self.stage_pin(self.public_implementation_commit())
        with self.assertRaisesRegex(ValueError, "Commit the service candidate"):
            self.check_pair()


if __name__ == "__main__":
    unittest.main()
