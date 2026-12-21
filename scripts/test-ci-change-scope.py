#!/usr/bin/env python3
"""Exercise the actual selector against real Git commits; fixtures are generated text only."""
from pathlib import Path
import runpy
import subprocess
from tempfile import TemporaryDirectory
import unittest

SCRIPT = Path(__file__).with_name("ci-change-scope.py").resolve()
CLASSIFY = runpy.run_path(str(SCRIPT))["classify"]


class Scope(unittest.TestCase):
    def git(self, *args):
        return subprocess.check_output(["git", "-c", "user.name=CI", "-c",
                                        "user.email=ci@example.invalid", *args], cwd=self.repo, text=True).strip()

    def test_real_git_diff(self):
        for old, new, expected in (
            ("packaging/web/input.txt", "docs/ci-policy.md", "web"),
            ("docs/ci-policy.md", "packaging/web/input.txt", "web"),
            ("packaging/web/input.txt", None, "web"),
            ("docs/ci-policy.md", "docs/contributors.md", "docs"),
            ("docs/ci-policy.md", "docs/unknown\npath.md", "full"),
            ("docs/control-protocol.md", "docs/ci-policy.md", "full"),
            ("Cargo.lock", "Cargo.lock", "full"),
            ("crates/local/src/lib.rs", "crates/local/src/lib.rs", "native"),
            ("scripts/ci-web-first-aggregate.py", "scripts/ci-web-first-aggregate.py", "ci-logic"),
            (".github/workflows/ci.yml", ".github/workflows/ci.yml", "full"),
        ):
            with self.subTest(old=old, new=new), TemporaryDirectory() as tmp:
                self.repo = Path(tmp)
                self.git("init", "-q", "-b", "main")
                (self.repo / old).parent.mkdir(parents=True, exist_ok=True)
                (self.repo / old).write_text("original\n")
                self.git("add", ".")
                self.git("commit", "-qm", "base")
                base = self.git("rev-parse", "HEAD")
                self.git("switch", "-qc", "pr")
                if new is None:
                    self.git("rm", "--", old)
                elif old == new:
                    (self.repo / old).write_text("modified\n")
                    self.git("add", "--", old)
                else:
                    (self.repo / new).parent.mkdir(parents=True, exist_ok=True)
                    self.git("mv", "--", old, new)
                self.git("commit", "-qm", "PR update")
                head = self.git("rev-parse", "HEAD")
                self.git("switch", "-q", "main")
                self.git("merge", "--no-ff", "-qm", "integration", "pr")
                def scope(b, h):
                    return subprocess.run(["python3", str(SCRIPT), b, h], cwd=self.repo,
                                          text=True, capture_output=True, check=True).stdout.strip()
                self.assertEqual(scope(base, head), expected)
                self.assertEqual(scope(base, base), "unknown")  # stale head cannot qualify
                self.assertEqual(scope("", head), "unknown")

    def test_malformed_git_stream_cannot_narrow(self):
        for raw in (b"M\0docs/ci-policy.md", b"M\0", b"?\0docs/ci-policy.md\0",
                    b"R100\0docs/ci-policy.md\0docs/contributors.md\0", b"D\0../file\0"):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                CLASSIFY(raw)
        self.assertEqual(CLASSIFY(b""), "full")


if __name__ == "__main__":
    unittest.main()
