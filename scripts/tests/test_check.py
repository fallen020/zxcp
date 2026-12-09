# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests for the quality gate runner script."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import ModuleType
from unittest import mock


def load_check() -> ModuleType:
    """Load the gate runner script as a module."""
    path = Path(__file__).resolve().parent.parent / "check.py"
    spec = importlib.util.spec_from_file_location("check", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load gate runner script: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


check = load_check()


def completed(
    command: list[str], returncode: int = 0, stdout: str = ""
) -> subprocess.CompletedProcess[str]:
    """Build a completed-process result for a mocked subprocess call."""
    return subprocess.CompletedProcess(
        args=command,
        returncode=returncode,
        stdout=stdout,
        stderr="",
    )


def fake_git(
    bases: dict[str, str] | None = None,
    committed: dict[str, str] | None = None,
    unstaged: str = "",
    staged: str = "",
    untracked: str = "",
    upstream: str | None = None,
    calls: list[list[str]] | None = None,
) -> object:
    """Build a mocked git runner with canned output per git operation.

    Args:
        bases: Map from a base candidate ref to the merge-base SHA that
            resolving it should produce. Candidates not in the map fail.
        committed: Map from a merge-base SHA to the diff output for
            that base.
        unstaged: Diff output for unstaged changes.
        staged: Diff output for staged changes.
        untracked: Output for untracked files.
        upstream: Upstream ref for the current branch, or ``None`` when
            the branch has no upstream.
        calls: List that receives a copy of every argv, when given.
    """
    bases = bases or {}
    committed = committed or {}

    def run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
        if calls is not None:
            calls.append(list(command))
        if command[1:2] == ["rev-parse"]:
            if upstream is None:
                return completed(command, returncode=128)
            return completed(command, stdout=f"{upstream}\n")
        if "merge-base" in command:
            candidate = command[command.index("merge-base") + 1]
            sha = bases.get(candidate)
            if sha is None:
                return completed(command, returncode=128)
            return completed(command, stdout=f"{sha}\n")
        if "--others" in command:
            return completed(command, stdout=untracked)
        if "--cached" in command:
            return completed(command, stdout=staged)
        if "HEAD" in command and len(command) > 3 and command[3] in committed:
            return completed(command, stdout=committed[command[3]])
        if "diff" in command and "HEAD" in command:
            return completed(command)
        return completed(command, stdout=unstaged)

    return run


class ChangedPythonScriptsTests(unittest.TestCase):
    """Check change detection and base resolution with mocked git."""

    def test_committed_script_change_is_detected(self) -> None:
        """A script changed on the branch since the base is detected."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "scripts/build-bridge.py\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(changed, {"scripts/build-bridge.py"})
        self.assertTrue(used_base)

    def test_no_python_change_is_empty(self) -> None:
        """No script changes anywhere means Ruff does not need to run."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "README.md\nscripts/notes.txt\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(changed, set())
        self.assertTrue(used_base)

    def test_staged_only_change_is_detected(self) -> None:
        """A staged but uncommitted script change is detected."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": ""},
            staged="scripts/check.py\n",
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)

    def test_nested_test_script_change_is_detected(self) -> None:
        """A changed test module under the tests directory is detected."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "scripts/tests/test_check.py\nscripts/other/tool.py\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(changed, {"scripts/tests/test_check.py"})
        self.assertTrue(used_base)

    def test_python_tooling_change_is_detected(self) -> None:
        """Python tooling files count as changes for the Ruff checks."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "scripts/pyproject.toml\nscripts/.gitignore\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(
            changed,
            {"scripts/pyproject.toml", "scripts/.gitignore"},
        )
        self.assertTrue(used_base)

    def test_no_base_available_falls_back_to_working_tree(self) -> None:
        """Without any base, only working-tree changes are detected."""
        run = fake_git(unstaged="scripts/check.py\n")
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, notes = check.changed_python_scripts(Path("repo"), environ={})
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertFalse(used_base)
        self.assertTrue(any("HEAD" in note for note in notes))

    def test_github_base_ref_takes_precedence_over_upstream(self) -> None:
        """CI base ref wins over the branch upstream when both exist."""
        run = fake_git(
            bases={"origin/main": "ghsha", "origin/dev": "upsha"},
            committed={
                "ghsha": "scripts/check.py\n",
                "upsha": "scripts/build-bridge.py\n",
            },
            upstream="origin/dev",
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"GITHUB_BASE_REF": "main"}
            )
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)

    def test_base_argument_overrides_environment(self) -> None:
        """An explicit base argument wins over environment variables."""
        run = fake_git(
            bases={"mybase": "exsha", "origin/main": "ghsha"},
            committed={
                "exsha": "scripts/check.py\n",
                "ghsha": "scripts/build-bridge.py\n",
            },
            upstream="origin/dev",
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"),
                explicit_base="mybase",
                environ={"ZXCP_CHECK_BASE": "envbase", "GITHUB_BASE_REF": "main"},
            )
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)

    def test_upstream_used_without_environment(self) -> None:
        """The branch upstream is the base when nothing else is set."""
        run = fake_git(
            bases={"origin/dev": "upsha"},
            committed={"upsha": "scripts/check.py\n"},
            upstream="origin/dev",
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(Path("repo"), environ={})
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)

    def test_push_base_from_environment_is_used(self) -> None:
        """A base SHA from the environment (push event) is used."""
        run = fake_git(
            bases={"before123": "sha1"},
            committed={"sha1": "scripts/check.py\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "before123"}
            )
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)

    def test_parent_fallback_catches_newest_commit(self) -> None:
        """With no other base, the parent commit still catches changes."""
        run = fake_git(
            bases={"HEAD^": "parentsha"},
            committed={"parentsha": "scripts/build-bridge.py\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(Path("repo"), environ={})
        self.assertEqual(changed, {"scripts/build-bridge.py"})
        self.assertTrue(used_base)

    def test_origin_head_discovery_is_used(self) -> None:
        """The discovered default-branch ref is used when present."""
        run = fake_git(
            bases={"origin/HEAD": "defsha"},
            committed={"defsha": "scripts/check.py\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(Path("repo"), environ={})
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)

    def test_zero_sha_base_is_ignored(self) -> None:
        """An all-zero base SHA is skipped in favour of the next option."""
        run = fake_git(
            bases={"origin/main": "ghsha"},
            committed={"ghsha": "scripts/check.py\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, notes = check.changed_python_scripts(
                Path("repo"),
                environ={"ZXCP_CHECK_BASE": "0" * 40, "GITHUB_BASE_REF": "main"},
            )
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)
        self.assertTrue(any("zero" in note.lower() for note in notes))

    def test_no_python_change_still_skips_with_parent_fallback(self) -> None:
        """Non-Python changes in the newest commit leave the set empty."""
        run = fake_git(
            bases={"HEAD^": "parentsha"},
            committed={"parentsha": "README.md\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(Path("repo"), environ={})
        self.assertEqual(changed, set())
        self.assertTrue(used_base)

    def test_failed_committed_diff_falls_back_to_all_scripts(self) -> None:
        """The fallback treats every script as changed when the diff fails."""

        def run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            if "merge-base" in command:
                return completed(command, stdout="sha1\n")
            if "rev-parse" in command:
                return completed(command, returncode=128)
            if "diff" in command and "HEAD" in command:
                return completed(command, returncode=128)
            return completed(command)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "scripts" / "tests").mkdir(parents=True)
            (root / "scripts" / "check.py").write_text("", encoding="utf-8")
            (root / "scripts" / "tests" / "test_check.py").write_text("", encoding="utf-8")
            with mock.patch.object(check.subprocess, "run", side_effect=run):
                changed, used_base, _notes = check.changed_python_scripts(
                    root, environ={"ZXCP_CHECK_BASE": "devbase"}
                )
        self.assertEqual(
            changed,
            {"scripts/check.py", "scripts/tests/test_check.py"},
        )
        self.assertTrue(used_base)

    def test_failed_untracked_listing_falls_back_to_all_scripts(self) -> None:
        """The fallback treats every script as changed when ls-files fails."""

        def run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            if "--others" in command:
                return completed(command, returncode=128)
            if "merge-base" in command:
                return completed(command, stdout="sha1\n")
            if "rev-parse" in command:
                return completed(command, returncode=128)
            if "diff" in command and "HEAD" in command:
                return completed(command, stdout="scripts/check.py\n")
            return completed(command)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "scripts" / "tests").mkdir(parents=True)
            (root / "scripts" / "check.py").write_text("", encoding="utf-8")
            (root / "scripts" / "build-bridge.py").write_text("", encoding="utf-8")
            (root / "scripts" / "tests" / "test_check.py").write_text("", encoding="utf-8")
            with mock.patch.object(check.subprocess, "run", side_effect=run):
                changed, used_base, _notes = check.changed_python_scripts(
                    root, environ={"ZXCP_CHECK_BASE": "devbase"}
                )
        self.assertEqual(
            changed,
            {
                "scripts/check.py",
                "scripts/build-bridge.py",
                "scripts/tests/test_check.py",
            },
        )
        self.assertTrue(used_base)

    def test_committed_diff_passes_no_renames(self) -> None:
        """The committed diff passes --no-renames so renamed paths stay visible."""
        calls: list[list[str]] = []
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "scripts/check.py\n"},
            calls=calls,
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            check.changed_python_scripts(Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"})
        committed_calls = [command for command in calls if "diff" in command and "HEAD" in command]
        self.assertTrue(committed_calls)
        self.assertTrue(all("--no-renames" in command for command in committed_calls))

    def test_unresolvable_base_falls_through_to_next_option(self) -> None:
        """A base that cannot be resolved falls back to the next option."""
        run = fake_git(
            bases={"origin/main": "ghsha"},
            committed={"ghsha": "scripts/check.py\n"},
        )
        with mock.patch.object(check.subprocess, "run", side_effect=run):
            changed, used_base, notes = check.changed_python_scripts(
                Path("repo"),
                explicit_base="missing-base",
                environ={"GITHUB_BASE_REF": "main"},
            )
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)
        self.assertTrue(any("missing-base" in note for note in notes))


class ScopeSelectionTests(unittest.TestCase):
    """Check pure scope selection for the --only option."""

    def test_single_scope(self) -> None:
        """One scope name selects only that scope."""
        self.assertEqual(check.select_scopes("python"), ("python",))
        self.assertEqual(check.select_scopes("rust"), ("rust",))
        self.assertEqual(check.select_scopes("jvm"), ("jvm",))
        self.assertEqual(check.select_scopes("workflow"), ("workflow",))

    def test_multiple_scopes_use_canonical_order(self) -> None:
        """Requested scopes are returned in run order without duplicates."""
        self.assertEqual(check.select_scopes("jvm,rust"), ("rust", "jvm"))
        self.assertEqual(
            check.select_scopes("jvm,python,rust,rust"),
            ("python", "rust", "jvm"),
        )
        self.assertEqual(
            check.select_scopes("workflow,jvm,python"),
            ("python", "jvm", "workflow"),
        )

    def test_unknown_scope_is_rejected(self) -> None:
        """The function rejects unknown scope names."""
        with self.assertRaises(ValueError):
            check.select_scopes("golang")

    def test_empty_scope_is_rejected(self) -> None:
        """The function rejects empty input and empty list entries."""
        with self.assertRaises(ValueError):
            check.select_scopes("")
        with self.assertRaises(ValueError):
            check.select_scopes("rust,")

    def test_invalid_only_argument_exits_with_usage_error(self) -> None:
        """The CLI rejects an invalid --only value before running gates."""
        stderr = io.StringIO()
        with (
            contextlib.redirect_stderr(stderr),
            self.assertRaises(SystemExit) as raised,
        ):
            check.main(["--only", "bogus"])
        self.assertEqual(raised.exception.code, 2)


class WorkflowGateTests(unittest.TestCase):
    """Check workflow lint gate helpers."""

    def test_workflow_files_lists_workflow_yamls_in_order(self) -> None:
        """Workflow linting targets the workflow YAML files only."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            workflows = root / ".github" / "workflows"
            workflows.mkdir(parents=True)
            (workflows / "ci.yml").write_text("name: CI\n", encoding="utf-8")
            (workflows / "release.yml").write_text("name: Release\n", encoding="utf-8")
            (workflows / "notes.txt").write_text("ignore\n", encoding="utf-8")
            self.assertEqual(
                check.workflow_files(root),
                [
                    str(Path(".github") / "workflows" / "ci.yml"),
                    str(Path(".github") / "workflows" / "release.yml"),
                ],
            )


class GateCommandTests(unittest.TestCase):
    """Check the gate list and its order."""

    def test_gate_commands_run_in_documented_order(self) -> None:
        """The five gates are formatting, lint, test, docs, and JVM build."""
        wrapper = "gradlew.bat" if sys.platform == "win32" else "gradlew"
        jvm_command = [str(Path("repo") / "bridge-jvm" / wrapper)]
        if sys.platform == "win32":
            jvm_command = [
                os.environ.get("COMSPEC", "cmd.exe"),
                "/c",
                wrapper,
            ]
        jvm_command += ["ktlintCheck", "detekt", "test", "build"]
        commands = [command for command, _cwd in check.gate_commands(Path("repo"))]
        self.assertEqual(
            commands,
            [
                ["cargo", "fmt", "--all", "--check"],
                [
                    "cargo",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--all-features",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                ],
                ["cargo", "test", "--workspace", "--locked"],
                ["cargo", "doc", "--workspace", "--no-deps", "--locked"],
                jvm_command,
            ],
        )

    def test_windows_jvm_command_uses_command_interpreter(self) -> None:
        """The Windows branch runs the batch wrapper through ``COMSPEC``."""
        with (
            mock.patch.object(check.platform, "system", return_value="Windows"),
            mock.patch.dict(os.environ, {"COMSPEC": r"C:\Windows\System32\cmd.exe"}),
        ):
            command = check.wrapper_command(Path("repo") / "bridge-jvm", "build")
        self.assertEqual(
            command,
            [
                r"C:\Windows\System32\cmd.exe",
                "/c",
                "gradlew.bat",
                "build",
            ],
        )

    def test_jvm_gate_runs_in_bridge_project(self) -> None:
        """The JVM gate runs with the bridge project as working directory."""
        gates = check.gate_commands(Path("repo"))
        self.assertEqual(gates[-1][1], Path("repo") / "bridge-jvm")


if __name__ == "__main__":
    unittest.main()
