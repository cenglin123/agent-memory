"""Synthetic additions only. No reads of a host session, credential store or home."""
import subprocess
import tempfile
import unittest
from pathlib import Path

import check_additions as guard


class AddedLines(unittest.TestCase):
    def test_diff_ranges(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def git(*args):
                return subprocess.check_output(["git", "-c", "core.autocrlf=false", *args], cwd=root)

            git("init", "-q")
            filename = "示例 文件.md"
            doc = root / filename
            home = "X:" + "\\Users\\" + "fixture\\a"
            doc.write_text(home + "\nbaseline\n", encoding="utf-8")
            git("add", "--", filename)
            git("-c", "user.name=fixture", "-c", "user.email=test@example.invalid",
                "-c", "commit.gpgsign=false", "-c", "core.hooksPath=unused",
                "commit", "-qm", "test: fixture")
            base = git("rev-parse", "HEAD").decode().strip()
            doc.write_text(home + "\n<user-home>/a\n", encoding="utf-8")
            self.assertEqual(guard.check(root), [])
            doc.write_text(home + "\n++ " + home + "\n", encoding="utf-8")
            git("add", "--", filename)
            doc.write_text(home + "\nclean\n", encoding="utf-8")
            problems = guard.check(root)
            self.assertEqual(problems, [filename + ":2 personal home path"])
            self.assertNotIn(home, str(problems))
            git("-c", "user.name=fixture", "-c", "user.email=test@example.invalid",
                "-c", "commit.gpgsign=false", "-c", "core.hooksPath=unused",
                "commit", "-qm", "test: added line")
            self.assertEqual(guard.check(root, base), problems)
            self.assertEqual(guard.check(root, "0" * 40), [
                filename + ":1 personal home path", filename + ":2 personal home path",
            ])

    def test_patterns_and_no_content_in_diagnostics(self):
        header = "diff --git a/demo b/demo\n--- a/demo\n+++ b/demo\n@@ -0,0 +1 @@\n+"
        for secret in (
            "sk-" + "x" * 45, "github_pat_" + "a" * 60,
            "-----BEGIN " + "PRIVATE KEY-----", "postgres://" + "db:demo@localhost",
            "/" + "home/u/foo", "/".join(("D:", "Users", "fixture", "")),
        ):
            messages = guard.findings(header + secret)
            self.assertEqual(len(messages), 1)
            self.assertNotIn(secret, messages[0])
        self.assertEqual(guard.findings(header + "<user-home>/test"), [])
        self.assertEqual(guard.findings(header + "https://example.com/docs"), [])
        self.assertEqual(guard.findings(header + "https://example.com/users/<name>"), [])


if __name__ == "__main__":
    unittest.main()
