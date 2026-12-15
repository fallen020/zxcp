# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests for the quality gate runner script."""

from __future__ import annotations

import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

from tests import FakeRunner, load_script

check = load_script("check", "check.py")


def completed(
    command: list[str], returncode: int = 0, stdout: str = ""
) -> subprocess.CompletedProcess[str]:
    """Build a completed-process result for a mocked subprocess call.

    Canned path lists are written newline-separated; a command that
    passes ``-z`` receives the same list NUL-separated, as Git does.
    """
    if "-z" in command:
        stdout = stdout.replace("\n", "\x00")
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
        if "HEAD" in command and len(command) > 3:
            sha = command[command.index("HEAD") - 1]
            if sha in committed:
                return completed(command, stdout=committed[sha])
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
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(changed, {"scripts/tests/test_check.py"})
        self.assertTrue(used_base)

    def test_python_tooling_change_is_detected(self) -> None:
        """Python tooling files count as changes for the Ruff checks."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "scripts/pyproject.toml\nscripts/.gitignore\nscripts/uv.lock\n"},
        )
        with mock.patch.object(subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(
            changed,
            {"scripts/pyproject.toml", "scripts/.gitignore", "scripts/uv.lock"},
        )
        self.assertTrue(used_base)

    def test_no_base_available_falls_back_to_working_tree(self) -> None:
        """Without any base, only working-tree changes are detected."""
        run = fake_git(unstaged="scripts/check.py\n")
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(Path("repo"), environ={})
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)

    def test_push_base_from_environment_is_used(self) -> None:
        """A base SHA from the environment (push event) is used."""
        run = fake_git(
            bases={"before123": "sha1"},
            committed={"sha1": "scripts/check.py\n"},
        )
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(Path("repo"), environ={})
        self.assertEqual(changed, {"scripts/build-bridge.py"})
        self.assertTrue(used_base)

    def test_origin_head_discovery_is_used(self) -> None:
        """The discovered default-branch ref is used when present."""
        run = fake_git(
            bases={"origin/HEAD": "defsha"},
            committed={"defsha": "scripts/check.py\n"},
        )
        with mock.patch.object(subprocess, "run", side_effect=run):
            changed, used_base, _notes = check.changed_python_scripts(Path("repo"), environ={})
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)

    def test_zero_sha_base_is_ignored(self) -> None:
        """An all-zero base SHA is skipped in favour of the next option."""
        run = fake_git(
            bases={"origin/main": "ghsha"},
            committed={"ghsha": "scripts/check.py\n"},
        )
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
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
            with mock.patch.object(subprocess, "run", side_effect=run):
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
            with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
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
        with mock.patch.object(subprocess, "run", side_effect=run):
            changed, used_base, notes = check.changed_python_scripts(
                Path("repo"),
                explicit_base="missing-base",
                environ={"GITHUB_BASE_REF": "main"},
            )
        self.assertEqual(changed, {"scripts/check.py"})
        self.assertTrue(used_base)
        self.assertTrue(any("missing-base" in note for note in notes))

    def test_path_lists_are_read_without_display_quoting(self) -> None:
        """Path lists use NUL termination so quoted names stay raw."""

        def run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            if "merge-base" in command:
                return completed(command, stdout="sha1\n")
            if "rev-parse" in command:
                return completed(command, returncode=128)
            if "diff" in command and "HEAD" in command:
                if "-z" in command:
                    return completed(command, stdout="scripts/café.py\x00scripts/my file.py\x00")
                return completed(
                    command,
                    stdout='"scripts/caf\\303\\251.py"\n"scripts/my file.py"\n',
                )
            return completed(command)

        with mock.patch.object(subprocess, "run", side_effect=run):
            changed, _used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(changed, {"scripts/café.py", "scripts/my file.py"})

    def test_non_utf8_path_survives_path_decoding(self) -> None:
        """A Latin-1 path byte is escaped, not a decode traceback."""

        def run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            if "merge-base" in command:
                return completed(command, stdout="sha1\n")
            if "rev-parse" in command:
                return completed(command, returncode=128)
            if "diff" in command and "HEAD" in command:
                raw = b"scripts/caf\xe9.py\x00"
                encoding = kwargs.get("encoding") or "utf-8"
                errors = kwargs.get("errors") or "strict"
                assert isinstance(encoding, str)
                assert isinstance(errors, str)
                stdout = raw.decode(encoding, errors)
                return subprocess.CompletedProcess(
                    args=command, returncode=0, stdout=stdout, stderr=""
                )
            return completed(command)

        with mock.patch.object(subprocess, "run", side_effect=run):
            changed, _used_base, _notes = check.changed_python_scripts(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(changed, {"scripts/caf\udce9.py"})


class ScopeSelectionTests(unittest.TestCase):
    """Check --only argument validation at the CLI."""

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


class ActionlintPathTests(unittest.TestCase):
    """Check PATH-only actionlint resolution: missing skips, present runs."""

    def _root_with_workflow(self, directory: str) -> Path:
        """Build a fake root containing one workflow file.

        Args:
            directory: Temporary directory for the fake root.

        Returns:
            The fake repository root.
        """
        root = Path(directory)
        workflows = root / ".github" / "workflows"
        workflows.mkdir(parents=True)
        (workflows / "ci.yml").write_text("name: CI\n", encoding="utf-8")
        return root

    def _fake_actionlint(self, directory: str, *, windows: bool) -> Path:
        """Write a fake actionlint exiting 7, named for the platform.

        Args:
            directory: Directory to receive the fake executable.
            windows: Windows form (``actionlint.bat``); otherwise the
                extensionless POSIX shell script.

        Returns:
            The fake executable path.
        """
        if windows:
            fake = Path(directory) / "actionlint.bat"
            fake.write_bytes(b"@echo lint-run\r\nexit /b 7\r\n")
        else:
            fake = Path(directory) / "actionlint"
            fake.write_text("#!/bin/sh\necho lint-run\nexit 7\n", encoding="utf-8")
            fake.chmod(0o755)
        return fake

    def test_missing_actionlint_step_is_skipped_not_failed(self) -> None:
        """No actionlint on PATH gives a skip naming the install hint."""
        with tempfile.TemporaryDirectory() as directory:
            root = self._root_with_workflow(directory)
            with mock.patch.object(check.shutil, "which", return_value=None):
                steps = check.workflow_steps(root, check.Ctx())
        self.assertEqual(steps[0].skip_reason.startswith("actionlint not found"), True)
        self.assertIn("https://github.com/rhysd/actionlint/releases", steps[0].skip_reason)

    def test_main_missing_only_workflow_exits_zero_with_hint(self) -> None:
        """--only workflow with no actionlint exits 0 and prints the hint."""
        stdout = io.StringIO()
        with (
            mock.patch.object(check.shutil, "which", return_value=None),
            contextlib.redirect_stdout(stdout),
        ):
            result = check.main(["--only", "workflow", "--format", "plain"])
        self.assertEqual(result, 0)
        text = stdout.getvalue()
        self.assertIn("actionlint not found", text)
        self.assertIn("https://github.com/rhysd/actionlint/releases", text)
        self.assertIn("SKIP workflow:actionlint", text)

    def test_fake_actionlint_name_is_platform_executable(self) -> None:
        """The fake is ``actionlint.bat`` on Windows, extensionless elsewhere.

        Windows PATH lookup only matches PATHEXT extensions, so an
        extensionless fake can never be found or run there.
        """
        with tempfile.TemporaryDirectory() as directory:
            windows_fake = self._fake_actionlint(directory, windows=True)
            posix_fake = self._fake_actionlint(directory, windows=False)
            self.assertEqual(windows_fake.name, "actionlint.bat")
            self.assertEqual(posix_fake.name, "actionlint")
            if os.name != "nt":
                env = {"PATH": directory + os.pathsep + os.environ.get("PATH", "")}
                with mock.patch.dict(os.environ, env):
                    self.assertEqual(check.shutil.which("actionlint"), str(posix_fake))

    def test_fake_actionlint_exit_code_flows_through(self) -> None:
        """A PATH actionlint runs and its real exit code reaches the result."""
        with tempfile.TemporaryDirectory() as directory:
            root = self._root_with_workflow(directory)
            fake = self._fake_actionlint(directory, windows=os.name == "nt")
            with mock.patch.object(check.shutil, "which", return_value=str(fake)):
                steps = check.workflow_steps(root, check.Ctx())
            results, code = check.zxcp_ci.run_steps(
                steps,
                check.zxcp_ci.SubprocessRunner(),
                check.zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
            )
        self.assertEqual(steps[0].cmd[0], str(fake))
        self.assertEqual(results[0].status, "fail")
        self.assertEqual(results[0].exit_code, 7)
        self.assertEqual(code, 1)

    def test_list_shows_skip_reason_for_missing_actionlint(self) -> None:
        """--list reports the missing-tool skip reason without running."""
        stdout = io.StringIO()
        with (
            mock.patch.object(check.shutil, "which", return_value=None),
            contextlib.redirect_stdout(stdout),
        ):
            result = check.main(["--list", "--only", "workflow", "--format", "plain"])
        self.assertEqual(result, 0)
        self.assertIn("actionlint not found", stdout.getvalue())


class GateCommandTests(unittest.TestCase):
    """Check the JVM gate command and its working directory."""

    def test_windows_jvm_command_uses_command_interpreter(self) -> None:
        """The Windows branch runs the batch wrapper through ``COMSPEC``."""
        with mock.patch.dict(os.environ, {"COMSPEC": r"C:\Windows\System32\cmd.exe"}):
            steps = check.jvm_steps(Path("repo"), check.Ctx(windows=True))
        self.assertEqual(
            list(steps[0].cmd),
            [
                r"C:\Windows\System32\cmd.exe",
                "/c",
                "gradlew.bat",
                "ktlintCheck",
                "detekt",
                "check",
                "bridgeJar",
            ],
        )

    def test_rust_gate_commands_are_pinned(self) -> None:
        """The Rust gate is format, Clippy, test, and docs, in that order."""
        gates = check.rust_steps(Path("repo"), check.Ctx())
        self.assertEqual(
            [list(step.cmd) for step in gates],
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
            ],
        )
        self.assertTrue(all(step.cwd == Path("repo") for step in gates))

    def test_jvm_gate_command_is_pinned(self) -> None:
        """The JVM gate is one wrapper call with the pinned tasks."""
        steps = check.jvm_steps(Path("repo"), check.Ctx(windows=False))
        self.assertEqual(len(steps), 1)
        self.assertEqual(
            list(steps[0].cmd),
            [
                str(Path("repo") / "bridge-jvm" / "gradlew"),
                "ktlintCheck",
                "detekt",
                "check",
                "bridgeJar",
            ],
        )
        self.assertEqual(steps[0].cwd, Path("repo") / "bridge-jvm")

    def test_step_registry_matches_builders(self) -> None:
        """The static step id registry matches what builders produce."""
        for scope, builder in check.GATES.items():
            built = [step.id for step in builder(Path("repo"), check.Ctx(windows=False))]
            self.assertEqual(built, list(check.STEP_IDS[scope]))


class OnlyParsingTests(unittest.TestCase):
    """Check scope and step-id selection for ``--only``."""

    def test_step_id_selects_only_that_step(self) -> None:
        """A step id selects that step without its whole scope."""
        scopes, ids = check.parse_only("rust:clippy")
        self.assertEqual(scopes, ())
        self.assertEqual(ids, ("rust:clippy",))

    def test_fuzzy_unique_substring(self) -> None:
        """A unique substring such as clippy selects rust:clippy."""
        scopes, ids = check.parse_only("clippy")
        self.assertEqual(scopes, ())
        self.assertEqual(ids, ("rust:clippy",))

    def test_fuzzy_unique_prefix(self) -> None:
        """A unique prefix such as rus selects the rust scope."""
        scopes, ids = check.parse_only("rus")
        self.assertEqual(scopes, ("rust",))
        self.assertEqual(ids, ())

    def test_ambiguous_entry_is_rejected(self) -> None:
        """An entry matching several steps is an error listing them."""
        with self.assertRaises(ValueError) as raised:
            check.parse_only("python:ruff")
        self.assertIn("ambiguous", str(raised.exception))

    def test_unknown_entry_is_rejected(self) -> None:
        """An entry matching nothing is an error."""
        with self.assertRaises(ValueError):
            check.parse_only("bogus")

    def test_mixed_scopes_and_ids_use_canonical_order(self) -> None:
        """Mixed scopes and ids come back in canonical order."""
        scopes, ids = check.parse_only("workflow,rust:test,python")
        self.assertEqual(scopes, ("python", "workflow"))
        self.assertEqual(ids, ("rust:test",))

    def _resolved_step_ids(self, raw: str) -> list[str]:
        """Resolve an ``--only`` value to the step ids that would run.

        Args:
            raw: Comma-separated scope names and step ids.

        Returns:
            Selected step ids in canonical run order.
        """
        scopes, ids = check.parse_only(raw)
        ctx = check.Ctx(windows=False, force_python=True)
        return [step.id for step in check._selected_steps(Path("repo"), ctx, scopes, ids)]

    def test_scope_only_runs_whole_scope(self) -> None:
        """Naming a scope runs every step in that scope."""
        self.assertEqual(self._resolved_step_ids("python"), list(check.STEP_IDS["python"]))

    def test_step_only_runs_only_that_step(self) -> None:
        """Naming a step alone runs only that step, not its whole scope."""
        self.assertEqual(self._resolved_step_ids("python:ruff-check"), ["python:ruff-check"])
        self.assertEqual(self._resolved_step_ids("rust:clippy"), ["rust:clippy"])

    def test_mixed_scope_and_step_runs_both(self) -> None:
        """Named whole scopes run beside individually named steps."""
        self.assertEqual(
            self._resolved_step_ids("workflow,rust:test,python"),
            [*check.STEP_IDS["python"], "rust:test", "workflow:actionlint"],
        )

    def test_scope_and_own_step_do_not_duplicate(self) -> None:
        """Naming a scope and its own step runs that step once."""
        resolved = self._resolved_step_ids("rust,rust:test")
        self.assertEqual(resolved, list(check.STEP_IDS["rust"]))


class ChangedScopesTests(unittest.TestCase):
    """Check path-to-scope mapping for ``--changed`` with mocked git."""

    def test_bridge_change_selects_jvm_and_rust(self) -> None:
        """A bridge-jvm change selects jvm plus rust, bridge first."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "bridge-jvm/src/Main.kt\ncrates/x/src/lib.rs\n"},
        )
        with mock.patch.object(subprocess, "run", side_effect=run):
            scopes, _notes, bridge_first, _paths = check.changed_scopes(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(scopes, ("rust", "jvm"))
        self.assertTrue(bridge_first)

    def test_build_bridge_change_selects_python_jvm_rust(self) -> None:
        """A build-bridge.py change selects python, jvm, and rust."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "scripts/build-bridge.py\n"},
        )
        with mock.patch.object(subprocess, "run", side_effect=run):
            scopes, _notes, bridge_first, _paths = check.changed_scopes(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(scopes, ("python", "rust", "jvm"))
        self.assertTrue(bridge_first)

    def test_unrelated_change_selects_nothing(self) -> None:
        """A README-only change selects no scope."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "README.md\n"},
        )
        with mock.patch.object(subprocess, "run", side_effect=run):
            scopes, _notes, bridge_first, _paths = check.changed_scopes(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(scopes, ())
        self.assertFalse(bridge_first)

    def test_unknown_paths_fall_back_to_jvm_first(self) -> None:
        """Failed change detection selects every scope, JVM first."""

        def fail_all(command: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            return completed(command, returncode=128)

        with mock.patch.object(subprocess, "run", side_effect=fail_all):
            scopes, _notes, bridge_first, paths = check.changed_scopes(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(scopes, check.SCOPES)
        self.assertIsNone(paths)
        self.assertTrue(bridge_first)
        ctx = check.Ctx(windows=False, force_python=True)
        step_ids = [
            step.id
            for step in check._selected_steps(
                Path("repo"), ctx, scopes, (), jvm_first=bridge_first
            )
        ]
        self.assertLess(
            step_ids.index(check.STEP_IDS["jvm"][0]),
            step_ids.index(check.STEP_IDS["rust"][0]),
        )

    def test_known_rust_change_keeps_canonical_order(self) -> None:
        """A known rust-only change does not force the JVM first."""
        run = fake_git(
            bases={"devbase": "sha1"},
            committed={"sha1": "crates/x/src/lib.rs\n"},
        )
        with mock.patch.object(subprocess, "run", side_effect=run):
            scopes, _notes, bridge_first, paths = check.changed_scopes(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        self.assertEqual(scopes, ("rust",))
        self.assertEqual(paths, {"crates/x/src/lib.rs"})
        self.assertFalse(bridge_first)


class ListPlanTests(unittest.TestCase):
    """Check ``--list`` and ``--plan`` output shapes."""

    def test_list_json_emits_steps(self) -> None:
        """--list --format json emits a steps array on stdout."""
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            result = check.main(["--list", "--format", "json", "--only", "rust"])
        payload = json.loads(stdout.getvalue())
        self.assertEqual(result, 0)
        self.assertEqual(
            [step["id"] for step in payload["steps"]],
            ["rust:fmt", "rust:clippy", "rust:test", "rust:doc"],
        )
        self.assertEqual(payload["steps"][0]["reason"], "selected")


class DoctorTests(unittest.TestCase):
    """Check ``--doctor`` rows with an injected probe."""

    def test_rows_compare_against_expectations(self) -> None:
        """Java 21 passes, missing cargo is reported with a hint."""
        versions = {
            "git": "git version 2.40",
            "uv": "uv 0.9.0",
            "cargo": None,
            "java": 'openjdk version "21.0.5" 2025-10-21',
            "actionlint": None,
        }
        rows = check.collect_doctor_rows(Path("repo"), probe=lambda name: versions.get(name))
        by_tool = {row.tool: row for row in rows}
        self.assertIsNone(by_tool["cargo"].version)
        self.assertIn("21.0.5", by_tool["java"].version or "")

    def test_doctor_exit_code_env_on_missing(self) -> None:
        """--doctor exits 3 when an expected tool is missing."""
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            result = check.main(
                ["--doctor"],
                doctor_probe=lambda _name: None,
            )
        self.assertEqual(result, 3)
        self.assertIn("✗", stdout.getvalue())


class JobsTimeoutFlagTests(unittest.TestCase):
    """Check ``--jobs``/``--timeout`` plumbing through main."""

    def test_timeout_and_jobs_reach_runner(self) -> None:
        """The runner receives the timeout and the run passes."""
        with tempfile.TemporaryDirectory() as directory:
            result = check.main(
                ["--only", "rust:fmt", "--timeout", "5", "--jobs", "2"],
                runner=(runner := FakeRunner()),
                reporter=check.zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                which=lambda name: "/bin/" + name,
                log_dir=Path(directory),
            )
        self.assertEqual(result, 0)
        self.assertEqual(runner.timeouts, [5.0])


class QuickFixForceTests(unittest.TestCase):
    """Check --quick/--fix run Ruff steps even on a clean tree."""

    def _run_main(self, argv: list[str]) -> tuple[int, list[str]]:
        """Run main with a recording runner and a clean python tree.

        Args:
            argv: Command-line arguments.

        Returns:
            Process code and step ids the runner actually ran.
        """
        with (
            tempfile.TemporaryDirectory() as directory,
            mock.patch.object(check, "changed_python_scripts", return_value=(set(), False, [])),
        ):
            code = check.main(
                argv,
                runner=(runner := FakeRunner()),
                reporter=check.zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                which=lambda _name: "/bin/tool",
                log_dir=Path(directory),
            )
        return code, [step.id for step in runner.steps]

    def test_quick_runs_ruff_on_clean_tree(self) -> None:
        """--quick runs both Ruff steps even with no python changes."""
        code, seen = self._run_main(["--quick", "--only", "python"])
        self.assertEqual(code, 0)
        self.assertIn("python:ruff-format", seen)
        self.assertIn("python:ruff-check", seen)

    def test_fix_runs_ruff_on_clean_tree(self) -> None:
        """--fix runs the Ruff format step even with no python changes."""
        code, seen = self._run_main(["--fix", "--only", "python"])
        self.assertEqual(code, 0)
        self.assertIn("python:ruff-format", seen)

    def test_explicit_ruff_check_runs_on_clean_tree_beside_other_scope(self) -> None:
        """An explicit Ruff check runs beside rust:fmt with no python changes."""
        code, seen = self._run_main(["--only", "python:ruff-check,rust:fmt"])
        self.assertEqual(code, 0)
        self.assertIn("python:ruff-check", seen)
        self.assertIn("rust:fmt", seen)
        self.assertNotIn("python:ruff-format", seen)

    def test_explicit_ruff_format_runs_on_clean_tree_beside_other_scope(self) -> None:
        """An explicit Ruff format run beside rust:fmt runs on a clean tree."""
        code, seen = self._run_main(["--only", "python:ruff-format,rust:fmt"])
        self.assertEqual(code, 0)
        self.assertIn("python:ruff-format", seen)
        self.assertIn("rust:fmt", seen)
        self.assertNotIn("python:ruff-check", seen)

    def test_whole_python_scope_keeps_clean_tree_ruff_skip(self) -> None:
        """A whole python scope without a Ruff step keeps the clean-tree skip."""
        code, seen = self._run_main(["--only", "python,rust:fmt"])
        self.assertEqual(code, 0)
        self.assertNotIn("python:ruff-format", seen)
        self.assertNotIn("python:ruff-check", seen)
        self.assertIn("python:unittest", seen)
        self.assertIn("rust:fmt", seen)


class ZeroStepsGuardTests(unittest.TestCase):
    """Check zero-step selections never exit green."""

    def test_quick_only_conflict_is_usage_error(self) -> None:
        """--quick --only rust:test selects nothing and exits 2."""
        stderr = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as directory,
            contextlib.redirect_stderr(stderr),
        ):
            code = check.main(
                ["--quick", "--only", "rust:test"],
                runner=object(),  # type: ignore[arg-type]
                reporter=check.zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                which=lambda _name: "/bin/tool",
                log_dir=Path(directory),
            )
        self.assertEqual(code, 2)
        self.assertIn("no steps selected", stderr.getvalue())

    def test_changed_clean_tree_is_not_green(self) -> None:
        """--changed with no scopes exits 2 instead of all green."""
        stderr = io.StringIO()
        with (
            mock.patch.object(check, "changed_scopes", return_value=((), [], False, set())),
            contextlib.redirect_stderr(stderr),
        ):
            code = check.main(
                ["--changed"],
                reporter=check.zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
            )
        self.assertEqual(code, 2)
        self.assertIn("no steps selected", stderr.getvalue())


class ChangedTableHoleTests(unittest.TestCase):
    """Check --changed covers tests/, composite actions, uv.lock."""

    def _scopes_for(self, committed: str) -> tuple[tuple[str, ...], bool]:
        """Resolve scopes for one committed path set.

        Args:
            committed: Newline-separated committed paths.

        Returns:
            Selected scopes and the bridge-first flag.
        """
        run = fake_git(bases={"devbase": "sha1"}, committed={"sha1": committed})
        with mock.patch.object(subprocess, "run", side_effect=run):
            scopes, _notes, bridge_first, _paths = check.changed_scopes(
                Path("repo"), environ={"ZXCP_CHECK_BASE": "devbase"}
            )
        return scopes, bridge_first

    def test_e2e_test_file_selects_rust(self) -> None:
        """tests/e2e/main.rs selects the rust scope."""
        scopes, _bridge = self._scopes_for("tests/e2e/main.rs\n")
        self.assertEqual(scopes, ("rust",))

    def test_composite_action_selects_workflow(self) -> None:
        """.github/actions changes select the workflow scope."""
        scopes, _bridge = self._scopes_for(".github/actions/bridge-jar/action.yml\n")
        self.assertEqual(scopes, ("workflow",))

    def test_cargo_toml_bak_selects_nothing(self) -> None:
        """Cargo.toml.bak does not false-positive the rust scope."""
        scopes, _bridge = self._scopes_for("Cargo.toml.bak\n")
        self.assertEqual(scopes, ())


class FuzzyLengthCaseTests(unittest.TestCase):
    """Check fuzzy --only minimum length and case handling."""

    def test_single_letter_is_rejected(self) -> None:
        """A one-letter entry is too short to resolve."""
        with self.assertRaises(ValueError):
            check.parse_only("r")

    def test_case_insensitive_match(self) -> None:
        """Mixed-case entries resolve like their lowercase forms."""
        self.assertEqual(check.parse_only("Rust")[0], ("rust",))
        self.assertEqual(check.parse_only("Clippy")[1], ("rust:clippy",))


class DoctorAccuracyTests(unittest.TestCase):
    """Check --doctor compares versions against gate expectations."""

    def _rows(self, versions: dict[str, str | None]) -> dict[str, check.DoctorRow]:
        """Collect doctor rows from a fake probe.

        Args:
            versions: Tool name to version text mapping.

        Returns:
            Rows keyed by tool name.
        """
        rows = check.collect_doctor_rows(Path("repo"), probe=lambda name: versions.get(name))
        return {row.tool: row for row in rows}

    def test_jdk25_is_not_ok_for_the_gate(self) -> None:
        """Java 25 is reported missing for the Java 21 gate expectation."""
        rows = self._rows({"java": 'openjdk version "25.0.5.1" 2026-11-17'})
        self.assertIsNone(rows["java"].version)
        self.assertIn("25", rows["java"].detail)

    def test_cargo_below_189_is_not_ok(self) -> None:
        """Ancient cargo does not satisfy the Rust 1.89 expectation."""
        rows = self._rows({"cargo": "cargo 0.1.0 (abc 2020-01-01)"})
        self.assertIsNone(rows["cargo"].version)
        rows = self._rows({"cargo": "cargo 1.89.0 (abc 2025-01-01)"})
        self.assertIsNotNone(rows["cargo"].version)

    def test_java_pickup_line_does_not_hide_version(self) -> None:
        """JAVA_TOOL_OPTIONS pickup lines do not mask the real version."""
        raw = 'Picked up JAVA_TOOL_OPTIONS: -Xmx1g\nopenjdk version "21.0.5" 2025-10-21'
        rows = self._rows({"java": raw})
        self.assertIsNotNone(rows["java"].version)
        self.assertIn("21.0.5", rows["java"].version or "")

    def test_optional_tools_do_not_fail_doctor(self) -> None:
        """Missing git/actionlint alone still exits doctor 0."""
        versions = {
            "git": None,
            "uv": "uv 0.9.0",
            "cargo": "cargo 1.100.1 (abc 2026-01-01)",
            "java": 'openjdk version "21.0.5" 2025-10-21',
            "actionlint": None,
        }
        with contextlib.redirect_stdout(io.StringIO()):
            result = check.main(["--doctor"], doctor_probe=lambda name: versions.get(name))
        self.assertEqual(result, 0)

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixture")
    def test_probe_honors_java_home(self) -> None:
        """probe_tool_version("java") uses JAVA_HOME like the Gradle wrapper."""
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            java = home / "bin" / "java"
            java.parent.mkdir(parents=True)
            java.write_text("#!/bin/sh\necho 'openjdk version \"17.0.9\"'\n", encoding="utf-8")
            java.chmod(0o755)
            with mock.patch.dict(os.environ, {"JAVA_HOME": str(home)}):
                probed = check.probe_tool_version("java")
        self.assertIn("17.0.9", probed or "")

    def test_probe_windows_quoted_java_home_uses_unquoted_path(self) -> None:
        """probe_tool_version strips quotes from JAVA_HOME on Windows."""
        calls: list[list[str]] = []

        def run(command: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            """Record the probe argv and report a Java 21 version."""
            calls.append(list(command))
            return completed(command, stdout='openjdk version "21.0.5" 2025-10-21\n')

        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "jdk"
            with (
                mock.patch.object(check.zxcp_ci, "is_windows", return_value=True),
                mock.patch.dict(os.environ, {"JAVA_HOME": f'"{home}"'}),
                mock.patch.object(subprocess, "run", side_effect=run),
            ):
                probed = check.probe_tool_version("java")
        self.assertIn("21.0.5", probed or "")
        self.assertEqual(calls, [[str(home / "bin" / "java.exe"), "-version"]])

    def test_probe_windows_empty_java_home_does_not_fall_back_to_path(self) -> None:
        """A set-but-empty JAVA_HOME probes nothing on Windows, never PATH java."""
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "jdk"
            for value in ("", '""', '"'):
                with (
                    self.subTest(value=value),
                    mock.patch.object(check.zxcp_ci, "is_windows", return_value=True),
                    mock.patch.dict(os.environ, {"JAVA_HOME": value}),
                    mock.patch.object(
                        check.shutil, "which", return_value=str(home / "bin" / "java.exe")
                    ) as which,
                    mock.patch.object(subprocess, "run") as run,
                ):
                    probed = check.probe_tool_version("java")
                self.assertIsNone(probed)
                which.assert_not_called()
                run.assert_not_called()

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixture")
    def test_uv_probe_exit_status_decides_installed(self) -> None:
        """A failed uv probe is not installed; a versioned exit 0 is."""
        cases = [
            ("echo 'uv 0.9.0'\nexit 1\n", None),
            ("echo 'uv 0.9.0'\n", "uv 0.9.0"),
            ("echo garbage\n", None),
            ("exit 1\n", None),
            ("", None),
        ]
        for script, expected in cases:
            with self.subTest(script=script), tempfile.TemporaryDirectory() as directory:
                uv = Path(directory) / "uv"
                uv.write_text(f"#!/bin/sh\n{script}", encoding="utf-8")
                uv.chmod(0o755)
                env = {"PATH": directory + os.pathsep + os.environ.get("PATH", "")}
                with mock.patch.dict(os.environ, env):
                    probed = check.probe_tool_version("uv")
                    rows = check.collect_doctor_rows(
                        Path("repo"),
                        probe=lambda name, bound=probed: bound if name == "uv" else None,
                    )
                row = {r.tool: r for r in rows}["uv"]
                self.assertEqual(row.version, expected)
                if expected is None and script != "echo garbage\n":
                    self.assertIsNone(probed)
                elif expected is not None:
                    self.assertEqual(probed, expected)

    def test_doctor_json_format(self) -> None:
        """--doctor --format json emits JSON rows on stdout."""

        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            result = check.main(
                ["--doctor", "--format", "json"],
                doctor_probe=lambda _name: None,
            )
        payload = json.loads(stdout.getvalue())
        self.assertEqual(result, 3)
        self.assertIn("doctor", payload)
        self.assertEqual(payload["doctor"][0]["tool"], "git")


class FingerprintTests(unittest.TestCase):
    """Check fingerprints are by file type and never follow links."""

    def _fingerprint(self, path: Path) -> str | None:
        """Return a fingerprint, failing if it does not return promptly.

        Args:
            path: Path to fingerprint.

        Returns:
            The fingerprint of path.
        """
        results: list[object] = []

        def run() -> None:
            """Compute the fingerprint on a guarded thread."""
            try:
                results.append(check._file_fingerprint(path))
            except BaseException as error:  # noqa: BLE001 - re-raised below
                results.append(error)

        thread = threading.Thread(target=run, daemon=True)
        thread.start()
        thread.join(timeout=5)
        self.assertFalse(thread.is_alive(), f"fingerprinting {path} did not return promptly")
        result = results[0]
        if isinstance(result, BaseException):
            raise result
        return result  # type: ignore[return-value]  # exceptions re-raised above

    def _make_symlink(self, link: Path, target: str) -> None:
        """Create a symlink, skipping when the platform refuses.

        Args:
            link: Link path to create.
            target: Link target text.
        """
        try:
            link.symlink_to(target)
        except OSError as error:
            self.skipTest(f"symlink creation unavailable on this platform: {error}")

    def test_symlink_to_device_file_fingerprints_link_text(self) -> None:
        """A link to a device file fingerprints its text without reading it."""
        target = "/dev/zero" if Path("/dev/zero").exists() else "missing-target"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self._make_symlink(root / "zero-a", target)
            self._make_symlink(root / "zero-b", target)
            self._make_symlink(root / "other", "some-other-target")
            (root / "regular").write_text(target, encoding="utf-8")
            fingerprint = self._fingerprint(root / "zero-a")
            self.assertIsNotNone(fingerprint)
            self.assertEqual(fingerprint, self._fingerprint(root / "zero-b"))
            self.assertNotEqual(fingerprint, self._fingerprint(root / "other"))
            self.assertNotEqual(fingerprint, self._fingerprint(root / "regular"))

    def test_regular_file_fingerprint_tracks_content(self) -> None:
        """Regular files fingerprint by content; missing files give None."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "a.txt").write_text("same\n", encoding="utf-8")
            (root / "b.txt").write_text("same\n", encoding="utf-8")
            (root / "c.txt").write_text("different\n", encoding="utf-8")
            self.assertEqual(self._fingerprint(root / "a.txt"), self._fingerprint(root / "b.txt"))
            self.assertNotEqual(
                self._fingerprint(root / "a.txt"), self._fingerprint(root / "c.txt")
            )
            self.assertIsNone(self._fingerprint(root / "missing.txt"))
            self.assertIsNone(self._fingerprint(root))

    def test_non_regular_file_is_skipped(self) -> None:
        """A FIFO is skipped by type instead of blocking on read."""
        if not hasattr(os, "mkfifo"):
            self.skipTest("mkfifo unavailable on this platform")
        with tempfile.TemporaryDirectory() as directory:
            fifo = Path(directory) / "pipe"
            os.mkfifo(fifo)
            self.assertIsNone(self._fingerprint(fifo))

    def test_fixed_files_detects_link_retarget(self) -> None:
        """Post-run fingerprints see a retargeted link as a changed file."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self._make_symlink(root / "link", "first-target")
            before = {"link": self._fingerprint(root / "link")}
            with mock.patch.object(check, "_working_tree_paths", return_value={"link"}):
                self.assertEqual(check._fixed_files(root, before), [])
                (root / "link").unlink()
                self._make_symlink(root / "link", "second-target")
                self.assertEqual(check._fixed_files(root, before), ["link"])

    def test_regular_file_cannot_mimic_symlink_fingerprint(self) -> None:
        """A file swapped for a link to its prefixed bytes is a changed file."""
        target = "some-target"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "swap").write_bytes(b"symlink\0" + target.encode("utf-8"))
            self._make_symlink(root / "link", target)
            self.assertNotEqual(self._fingerprint(root / "swap"), self._fingerprint(root / "link"))
            before = {"swap": self._fingerprint(root / "swap")}
            (root / "swap").unlink()
            self._make_symlink(root / "swap", target)
            with mock.patch.object(check, "_working_tree_paths", return_value={"swap"}):
                self.assertEqual(check._fixed_files(root, before), ["swap"])


class FixReportingMainTests(unittest.TestCase):
    """Check --fix reporting through check.main."""

    def test_main_fix_reports_only_new_changes_before_summary(self) -> None:
        """Pre-existing diffs are not attributed to the fix run."""

        out, err = io.StringIO(), io.StringIO()
        reporter = check.zxcp_ci.JsonReporter(out=out, err=err)

        with (
            tempfile.TemporaryDirectory() as directory,
            mock.patch.object(
                check,
                "_working_tree_paths",
                side_effect=[{"a.txt"}, {"a.txt", "crates/x.rs"}],
            ),
        ):
            code = check.main(
                ["--fix", "--only", "rust:fmt", "--format", "json"],
                runner=FakeRunner(),
                reporter=reporter,
                which=lambda _name: "/bin/tool",
                log_dir=Path(directory),
            )
        self.assertEqual(code, 0)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        fixed = [e for e in events if e["event"] == "fixed"]
        self.assertEqual(len(fixed), 1)
        self.assertEqual(fixed[0]["files"], ["crates/x.rs"])
        kinds = [e["event"] for e in events]
        self.assertLess(kinds.index("fixed"), kinds.index("summary"))

    def test_main_fix_reports_rewritten_already_dirty_files(self) -> None:
        """A file dirty before the run is reported when --fix rewrites it."""
        out, err = io.StringIO(), io.StringIO()
        reporter = check.zxcp_ci.JsonReporter(out=out, err=err)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "crates").mkdir()
            (root / "crates" / "dirty_rewritten.txt").write_text("before\n", encoding="utf-8")
            (root / "crates" / "dirty_untouched.txt").write_text("dirty\n", encoding="utf-8")
            (root / "crates" / "clean_fixed.txt").write_text("clean\n", encoding="utf-8")

            class RewritingRunner(FakeRunner):
                """Fake runner that rewrites files like a formatter."""

                def run(
                    self,
                    step: check.zxcp_ci.Step,
                    *,
                    fix: bool = False,
                    timeout: float | None = None,
                    on_tick: object = None,
                ) -> check.zxcp_ci.StepResult:
                    """Rewrite two files, leaving the third untouched."""
                    (root / "crates" / "dirty_rewritten.txt").write_text(
                        "after\n", encoding="utf-8"
                    )
                    (root / "crates" / "clean_fixed.txt").write_text("fixed\n", encoding="utf-8")
                    return super().run(step, fix=fix, timeout=timeout, on_tick=on_tick)

            with (
                mock.patch.object(check.zxcp_ci, "repo_root", return_value=root),
                mock.patch.object(
                    check,
                    "_working_tree_paths",
                    side_effect=[
                        {"crates/dirty_rewritten.txt", "crates/dirty_untouched.txt"},
                        {
                            "crates/dirty_rewritten.txt",
                            "crates/dirty_untouched.txt",
                            "crates/clean_fixed.txt",
                        },
                    ],
                ),
            ):
                code = check.main(
                    ["--fix", "--only", "rust:fmt", "--format", "json"],
                    runner=RewritingRunner(),
                    reporter=reporter,
                    which=lambda _name: "/bin/tool",
                    log_dir=root / "logs",
                )
        self.assertEqual(code, 0)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        fixed = [e for e in events if e["event"] == "fixed"]
        self.assertEqual(len(fixed), 1)
        self.assertEqual(
            fixed[0]["files"], ["crates/clean_fixed.txt", "crates/dirty_rewritten.txt"]
        )


class TimeoutValidationTests(unittest.TestCase):
    """Check --timeout rejects non-finite and non-positive values."""

    def test_timeout_validation(self) -> None:
        """Non-finite/non-positive timeouts are usage errors (exit 2)."""
        for value in ("nan", "inf", "-inf", "0", "-1"):
            with self.subTest(value=value):
                with self.assertRaises(SystemExit) as raised:
                    check.main([f"--timeout={value}", "--list"])
                self.assertEqual(raised.exception.code, 2)


class DoctorStyleTests(unittest.TestCase):
    """Check doctor rows use the shared symbol/padding style."""

    def test_doctor_snapshot_and_wrapping(self) -> None:
        """Rows align symbols/names; long hints wrap within 100 cols."""
        rows = [
            check.DoctorRow("git", "git version 2.40", "any", "install git"),
            check.DoctorRow(
                "java",
                None,
                "Java 21",
                "set JAVA_HOME to a JDK 21 install and make sure the "
                "JVM gate picks it up instead of any newer system JDK",
                detail='openjdk version "25.0.1"',
            ),
            check.DoctorRow(
                "actionlint",
                None,
                "1.7.12 on PATH (optional)",
                "install actionlint",
                required=False,
            ),
        ]
        text = check.format_doctor(rows)
        lines = text.splitlines()
        self.assertTrue(lines[0].startswith("✓ git"))
        self.assertTrue(all(len(line) <= 100 for line in lines))
        self.assertTrue(any(line.startswith("✗ java") for line in lines))
        self.assertTrue(any(line.startswith("○ actionlint") for line in lines))
        hint_lines = [line for line in lines if line.startswith(" " * 13) and line.strip()]
        self.assertGreaterEqual(len(hint_lines), 3)
        self.assertTrue(any("JAVA_HOME" in line for line in hint_lines))

    def test_doctor_ascii_symbols(self) -> None:
        """Ascii streams get ok/FAIL/- doctor symbols."""
        raw = io.BytesIO()
        out = io.TextIOWrapper(raw, encoding="ascii", errors="strict")
        rows = [check.DoctorRow("git", "2.40", "any", "hint")]
        text = check.format_doctor(rows, out_stream=out)
        self.assertTrue(text.startswith("ok git"))


class HelpStyleTests(unittest.TestCase):
    """Check --help lists generated steps and exit codes."""

    def test_check_help_lists_all_steps(self) -> None:
        """Help contains every step id from STEP_IDS and exit codes."""
        stdout = io.StringIO()
        with (
            contextlib.redirect_stdout(stdout),
            self.assertRaises(SystemExit) as raised,
        ):
            check.main(["--help"])
        self.assertEqual(raised.exception.code, 0)
        text = stdout.getvalue()
        for ids in check.STEP_IDS.values():
            for step_id in ids:
                self.assertIn(step_id, text)
        self.assertIn("Exit codes:", text)
        self.assertNotIn("[1/", text)
        self.assertNotIn("⠋", text)


class HelpGroupTests(unittest.TestCase):
    """Check grouped --help sections, flags, and valid examples."""

    def _help_text(self) -> str:
        """Capture check.py --help output.

        Returns:
            The full help text.
        """
        stdout = io.StringIO()
        with (
            contextlib.redirect_stdout(stdout),
            self.assertRaises(SystemExit) as raised,
        ):
            check.main(["--help"])
        self.assertEqual(raised.exception.code, 0)
        return stdout.getvalue()

    def test_group_headings_and_flags_present(self) -> None:
        """All four groups and every flag appear in --help."""
        text = self._help_text()
        for heading in ("General:", "Selection:", "Execution:", "Diagnostics:"):
            self.assertIn(heading, text)
        for flag in (
            "--help",
            "--verbose",
            "--format",
            "--jobs",
            "--serial",
            "--timeout",
            "--only",
            "--base",
            "--since",
            "--changed",
            "--list",
            "--plan",
            "--quick",
            "--fix",
            "--keep-going",
            "--doctor",
        ):
            self.assertIn(flag, text)

    def test_only_docs_explain_selection(self) -> None:
        """--only documentation covers scopes, ids, and matching rules."""
        text = self._help_text()
        for needle in (
            "python",
            "rust",
            "jvm",
            "workflow",
            "rust:clippy",
            "python:unittest",
            "comma-separated",
            "Case-insensitive",
            "3+",
            "Default: all",
        ):
            self.assertIn(needle, text)

    def test_examples_are_valid_commands(self) -> None:
        """Every example command uses known flags and resolvable targets."""
        import shlex

        text = self._help_text()
        known_flags = {
            "--help",
            "--verbose",
            "--format",
            "--jobs",
            "--serial",
            "--timeout",
            "--only",
            "--base",
            "--since",
            "--changed",
            "--list",
            "--plan",
            "--quick",
            "--fix",
            "--keep-going",
            "--doctor",
        }
        examples = [
            line.strip()
            for line in text.splitlines()
            if line.strip().startswith("uv run scripts/check.py")
        ]
        self.assertGreaterEqual(len(examples), 9)
        for example in examples:
            tokens = shlex.split(example)
            for token in tokens:
                if token.startswith("--only="):
                    check.parse_only(token.split("=", 1)[1])
                elif token.startswith("--"):
                    self.assertIn(token.split("=", 1)[0], known_flags)
            if "--only" in tokens:
                check.parse_only(tokens[tokens.index("--only") + 1])

    def test_help_narrow_width(self) -> None:
        """--help at COLUMNS=80 wraps within 80 columns."""
        script = Path(__file__).resolve().parent.parent / "check.py"
        env = dict(os.environ)
        env["COLUMNS"] = "80"
        completed = subprocess.run(
            [sys.executable, str(script), "--help"],
            capture_output=True,
            text=True,
            env=env,
            timeout=30,
            check=False,
        )
        self.assertEqual(completed.returncode, 0)
        for line in completed.stdout.splitlines():
            self.assertLessEqual(len(line), 80, line)


if __name__ == "__main__":
    unittest.main()
