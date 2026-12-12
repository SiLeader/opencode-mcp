import json
from pathlib import Path
import sys
import tempfile
import unittest

import compare


class Benchmark(unittest.TestCase):
    def test_runs_both_strategies_from_pinned_baseline_and_verifies_published_patch(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            project = root / "project"
            project.mkdir()
            compare.git(project, "init", "--quiet", "--template=")
            (project / "work.txt").write_text("baseline")
            compare.git(project, "add", "work.txt")
            compare.git(project, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                        "commit", "--quiet", "-m", "baseline")
            baseline = compare.git(project, "rev-parse", "HEAD").decode().strip()
            (project / "work.txt").write_text("uncommitted")
            driver = """
import json, sys
from pathlib import Path
assert json.load(sys.stdin)["acceptance_criteria"] == ["Create output.txt"]
assert Path("work.txt").read_text() == "baseline"
Path("output.txt").write_text(sys.argv[1])
Path(".git/unpublished").touch()
print(json.dumps({"revisions": 1, "gpt_input_tokens": 22}))
"""
            verify = """
from pathlib import Path
assert not Path(".git/unpublished").exists()
assert Path("output.txt").read_text() == "accepted"
"""
            out = root / "result"
            compare.compare({
                "project": str(project), "base_commit": baseline, "instruction": "Write output.txt",
                "acceptance_criteria": ["Create output.txt"],
                "verify": [sys.executable, "-c", verify],
                "direct": [sys.executable, "-c", driver, "accepted"],
                "delegated": [sys.executable, "-c", driver, "wrong"],
                "repetitions": 2,
            }, out)
            report = json.loads((out / "report.json").read_text())
            self.assertEqual([r["strategy"] for r in report["trials"]],
                             ["direct", "delegated", "delegated", "direct"])
            self.assertEqual(report["summary"]["direct"]["verification_pass_rate"], 1)
            self.assertEqual(report["summary"]["delegated"]["verification_pass_rate"], 0)
            self.assertEqual(report["summary"]["direct"]["gpt_input_tokens"]["median"], 22)
            self.assertIsNone(report["summary"]["delegated"]["local_input_tokens"]["median"])
            self.assertEqual((project / "work.txt").read_text(), "uncommitted")
            self.assertFalse((project / "output.txt").exists())
