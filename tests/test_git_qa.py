import subprocess
import os
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path

from home_mcp_gateway import git_qa as git


class GitTests(unittest.TestCase):
    def setUp(self):
        # Other tests may restore empty Git config values through os.environ;
        # on Windows those values are then absent from the native environment.
        # These local-only fixtures do not need inherited command-line config.
        previous_count = os.environ.get("GIT_CONFIG_COUNT")
        os.environ["GIT_CONFIG_COUNT"] = "0"
        self.addCleanup(self._restore_git_config_count, previous_count)
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.repo = self.root / "repo with spaces"
        self.repo.mkdir()
        self.run_git("init", "-b", "main")
        for key, value in (("user.name", "QA"), ("user.email", "qa@example.test"),
                           ("core.autocrlf", "false"), ("commit.gpgsign", "false")):
            self.run_git("config", key, value)
        (self.repo / "hello.txt").write_bytes(b"hello\n")
        self.run_git("add", ".")
        self.run_git("commit", "-m", "initial")
        self.sha = self.run_git("rev-parse", "HEAD").strip()
        self.workspace = self.root / "isolated" / "run-1"

    @staticmethod
    def _restore_git_config_count(previous_count):
        if previous_count is None:
            os.environ.pop("GIT_CONFIG_COUNT", None)
        else:
            os.environ["GIT_CONFIG_COUNT"] = previous_count

    def run_git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.repo), *args], stderr=subprocess.STDOUT).decode()

    def test_dirty_checkout_isolation_patch_diff_and_cleanup(self):
        (self.repo / "hello.txt").write_bytes(b"original dirty\n")
        (self.repo / "untracked.txt").write_text("keep")
        before = self.run_git("status", "--porcelain")
        created = git.git_worktree_create(str(self.repo), self.sha, str(self.workspace))
        self.assertEqual(created["repository"]["head"], self.sha)
        self.assertIsNone(created["repository"]["branch"])
        patch = "diff --git a/hello.txt b/hello.txt\n--- a/hello.txt\n+++ b/hello.txt\n@@ -1 +1 @@\n-hello\n+patched\n"
        git.git_apply_patch(str(self.workspace), patch, check_only=True)
        self.assertEqual((self.workspace / "hello.txt").read_text(), "hello\n")
        git.git_apply_patch(str(self.workspace), patch)
        self.assertIn("+patched", git.git_worktree_diff(str(self.workspace))["diff"])
        (self.workspace / "new file.txt").write_text("new")
        changes = git.git_changed_files(str(self.workspace))
        self.assertIn({"status": "M", "path": "hello.txt"}, changes["files"])
        self.assertIn({"status": "?", "path": "new file.txt"}, changes["files"])
        self.assertEqual(len(git.git_changed_files(str(self.workspace), ["hello.txt"])["files"]), 1)
        self.assertEqual(len(git.git_worktree_list(str(self.repo))["worktrees"]), 2)
        self.assertTrue(git.git_worktree_status(str(self.workspace))["dirty"])
        git.git_worktree_cleanup(str(self.repo), str(self.workspace), force=True)
        self.assertFalse(self.workspace.exists())
        self.assertEqual(self.run_git("status", "--porcelain"), before)
        self.assertEqual((self.repo / "hello.txt").read_bytes(), b"original dirty\n")

    def test_find_resolve_fetch_remote_head(self):
        subdir = self.repo / "subdir"
        subdir.mkdir()
        self.assertEqual(Path(git.git_resolve(str(subdir))["repository_root"]), self.repo)
        self.assertEqual(len(git.git_find(str(self.root))["repositories"]), 1)
        remote = self.root / "remote.git"
        subprocess.check_output(["git", "clone", "--bare", str(self.repo), str(remote)], stderr=subprocess.STDOUT)
        self.run_git("remote", "add", "origin", str(remote))
        self.assertEqual(git.git_remote_head(str(self.repo))["head"], self.sha)
        git.git_fetch(str(self.repo))
        self.run_git("branch", "--set-upstream-to", "origin/main")
        self.assertEqual(git.git_status(str(self.repo))["upstream"], "origin/main")
        self.assertTrue(git.git_resolve(str(remote))["bare"])

    def test_invalid_sha_and_patch_leave_files_untouched(self):
        with self.assertRaises(ValueError):
            git.git_worktree_create(str(self.repo), "HEAD", str(self.workspace))
        with self.assertRaises(ValueError):
            git.git_apply_patch(str(self.repo), "not a patch")
        self.assertFalse(git.git_status(str(self.repo))["dirty"])

    @unittest.skipUnless(os.name == "nt", "Windows fastsh integration")
    def test_fast_status_metadata_accepts_only_complete_matching_batch(self):
        from home_mcp_gateway import fastsh_runtime

        root = self.repo.as_posix()
        gitdir = (self.repo / ".git").as_posix()
        text = (
            f"=== [1 · repo] git rev-parse ===\nfalse\n{root}\n{gitdir}\n.git\n[1ms · external]\n\n"
            f"=== [2 · head] git rev-parse ===\n{self.sha}\n[1ms · external]\n\n"
            "=== [3 · branch] git symbolic-ref ===\nmain\n[1ms · external]\n\n"
            "=== [4 · upstream] git rev-parse ===\norigin/main\n[1ms · external]\n\n"
            "[1ms · 4 jobs · 4 external]"
        )
        response = {"ok": True, "is_error": False, "pid": 123, "text": text}
        with patch.object(fastsh_runtime, "find_fastsh_binary", return_value="fastsh"), \
             patch.object(fastsh_runtime, "fastsh_run_batch", return_value=response), \
             patch.object(fastsh_runtime, "fastsh_environment_matches", return_value=True) as env_match:
            result = git._fast_status_metadata(str(self.repo))
            self.assertEqual(result["head"], self.sha)
            self.assertEqual(result["common_dir"], str((self.repo / ".git").resolve()))
            env_match.assert_called_with(123)
            for bad in (text + "\nextra", text.replace("4 external", "3 external"),
                        text.replace("[1ms · external]", "[1ms · external · exit 1]", 1),
                        text.replace("origin/main", "origin/main\nextra")):
                response["text"] = bad
                self.assertIsNone(git._fast_status_metadata(str(self.repo)))
            response["text"] = text
            env_match.return_value = False
            self.assertIsNone(git._fast_status_metadata(str(self.repo)))

    @unittest.skipUnless(os.name == "nt", "Windows fastsh integration")
    def test_fast_status_matches_direct_for_tracked_branch(self):
        from home_mcp_gateway import fastsh_runtime

        if not fastsh_runtime.find_fastsh_binary():
            self.skipTest("fastsh unavailable")
        fastsh_runtime.close_all()
        self.addCleanup(fastsh_runtime.close_all)
        self.run_git("remote", "add", "origin", str(self.repo))
        self.run_git("fetch", "origin")
        self.run_git("branch", "--set-upstream-to", "origin/main")
        (self.repo / "untracked.txt").write_text("test", encoding="utf-8")
        with patch.object(git, "_fast_status_metadata", return_value=None):
            expected = git.git_status(str(self.repo))
        actual = git._fast_status_metadata(str(self.repo))
        self.assertIsNotNone(actual, "expected ordinary tracked checkout to use batch")
        self.assertEqual(git.git_status(str(self.repo)), expected)
