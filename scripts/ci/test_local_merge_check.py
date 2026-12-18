"""MAR-135: local_merge_check passes a clean union merge of a PR and fails one with anything extra."""

import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
import local_merge_check  # noqa: E402


def run(repo: pathlib.Path, *args: str) -> str:
    env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
           "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid",
           "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
    return subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True, text=True, env=env).stdout.strip()


class LocalMergeCheck(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = repo = pathlib.Path(self.tmp.name)
        run(repo, "init", "-q", "-b", "main")
        (repo / "docs").mkdir()
        (repo / ".gitattributes").write_text("docs/roadmap.md merge=union\n")
        (repo / "docs/roadmap.md").write_text("# Roadmap\n- [ ] **X-1: one.**\n")
        (repo / "code.txt").write_text("a\n")
        run(repo, "add", "-A")
        run(repo, "commit", "-qm", "base")
        run(repo, "checkout", "-qb", "pr")
        with open(repo / "docs/roadmap.md", "a") as f:
            f.write("- [ ] **X-3: the PR's.**\n")
        (repo / "code.txt").write_text("a\nb\n")
        run(repo, "commit", "-qam", "pr")
        self.head = run(repo, "rev-parse", "HEAD")
        run(repo, "checkout", "-q", "main")
        with open(repo / "docs/roadmap.md", "a") as f:
            f.write("- [ ] **X-2: main's.**\n")
        run(repo, "commit", "-qam", "main moved")
        self.before = run(repo, "rev-parse", "HEAD")
        run(repo, "merge", "-q", "--no-ff", "--no-edit", self.head)
        self.cwd = os.getcwd()
        os.chdir(repo)

    def tearDown(self):
        os.chdir(self.cwd)
        self.tmp.cleanup()

    def test_a_union_merge_of_the_pr_passes(self):
        text = (self.repo / "docs/roadmap.md").read_text()
        self.assertIn("X-2", text)
        self.assertIn("X-3", text)
        self.assertEqual(local_merge_check.check(self.before, self.head), [])

    def test_anything_extra_in_the_merge_fails(self):
        (self.repo / "code.txt").write_text("a\nb\nsneaked in\n")
        run(self.repo, "commit", "-q", "--amend", "-a", "--no-edit")
        problems = local_merge_check.check(self.before, self.head)
        self.assertTrue(any("code.txt" in p and "sneaked in" in p for p in problems), problems)

    def test_a_merge_of_another_head_fails(self):
        problems = local_merge_check.check(self.before, self.before)
        self.assertTrue(any("parents" in p for p in problems), problems)


if __name__ == "__main__":
    unittest.main()
