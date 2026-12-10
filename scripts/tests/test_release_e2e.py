# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests for the release binary test script."""

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import ModuleType
from unittest import mock


def load_release_e2e() -> ModuleType:
    """Load the hyphenated release script as a module."""
    path = Path(__file__).resolve().parent.parent / "release-e2e.py"
    spec = importlib.util.spec_from_file_location("release_e2e", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load release script: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


release_e2e = load_release_e2e()
ReleaseE2EError = release_e2e.ReleaseE2EError


def completed(command: list[str], returncode: int = 0) -> subprocess.CompletedProcess[str]:
    """Build a completed-process result for a mocked subprocess call."""
    return subprocess.CompletedProcess(
        args=command,
        returncode=returncode,
        stdout="",
        stderr="",
    )


def make_root(directory: str, *, with_jar: bool = True, with_binary: bool = True) -> Path:
    """Build a fake checkout root with a JAR and a release binary."""
    root = Path(directory)
    if with_jar:
        jar = release_e2e.bridge_jar_path(root)
        jar.parent.mkdir(parents=True)
        jar.write_text("jar", encoding="utf-8")
    if with_binary:
        binary = release_e2e.binary_path(root)
        binary.parent.mkdir(parents=True, exist_ok=True)
        binary.write_text("binary", encoding="utf-8")
        if os.name != "nt":
            binary.chmod(0o755)
    return root


class CommandShapeTests(unittest.TestCase):
    """Check the exact commands the script runs."""

    def test_binary_name_matches_the_operating_system(self) -> None:
        """Windows uses the executable suffix and other systems do not."""
        self.assertEqual(release_e2e.binary_name("Windows"), "zxcp.exe")
        self.assertEqual(release_e2e.binary_name("Linux"), "zxcp")
        self.assertTrue(
            release_e2e.binary_path(Path("root"), "Linux").is_relative_to(
                Path("root") / "target" / "release"
            )
        )

    def test_build_command_is_the_locked_release_build(self) -> None:
        """The optimized build uses the locked release profile."""
        self.assertEqual(
            release_e2e.build_command(),
            ["cargo", "build", "--release", "--locked"],
        )

    def test_e2e_command_selects_the_binary_level_suite(self) -> None:
        """The test command runs the binary-level suite for one package."""
        self.assertEqual(
            release_e2e.e2e_command(),
            [
                "cargo",
                "test",
                "-p",
                "zxcp-cli",
                "--locked",
                "--release",
                "--test",
                "e2e",
            ],
        )

    def test_live_platform_is_linux_x64_only(self) -> None:
        """Only Linux x64 counts as a supported live platform."""
        self.assertTrue(release_e2e.supported_live_platform("Linux", "x86_64"))
        self.assertFalse(release_e2e.supported_live_platform("Linux", "AMD64"))
        self.assertFalse(release_e2e.supported_live_platform("Darwin", "arm64"))
        self.assertFalse(release_e2e.supported_live_platform("Linux", "aarch64"))
        self.assertFalse(release_e2e.supported_live_platform("Windows", "AMD64"))

    def test_binary_path_honors_cargo_target_dir(self) -> None:
        """A relocated Cargo target directory is where the binary is."""
        root = Path("root")
        absolute = release_e2e.binary_path(
            root, "Linux", environ={"CARGO_TARGET_DIR": "/elsewhere/target"}
        )
        self.assertEqual(absolute, Path("/elsewhere/target") / "release" / "zxcp")
        relative = release_e2e.binary_path(
            root, "Linux", environ={"CARGO_TARGET_DIR": "custom-target"}
        )
        self.assertEqual(relative, root / "custom-target" / "release" / "zxcp")
        default = release_e2e.binary_path(root, "Linux", environ={})
        self.assertEqual(default, root / "target" / "release" / "zxcp")

    def test_smoke_commands_run_the_binary_directly(self) -> None:
        """Smoke commands cover help, version, and one JSON state command."""
        binary = Path("target/release/zxcp")
        data_dir = Path("data dir")
        commands = release_e2e.smoke_commands(binary, data_dir)
        self.assertEqual(commands[0], [str(binary), "--help"])
        self.assertEqual(commands[1], [str(binary), "--version"])
        self.assertEqual(
            commands[2],
            [str(binary), "--json", "--data-dir", str(data_dir), "repo", "list"],
        )


class VerifyBinaryTests(unittest.TestCase):
    """Check release binary verification."""

    def test_missing_binary_is_reported_with_its_path(self) -> None:
        """A missing release binary fails with the expected path."""
        with tempfile.TemporaryDirectory() as directory:
            missing = Path(directory) / "zxcp"
            with self.assertRaises(ReleaseE2EError) as raised:
                release_e2e.verify_binary(missing)
        self.assertIn(str(missing), str(raised.exception))

    def test_executable_binary_is_accepted(self) -> None:
        """An executable release binary passes verification."""
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "zxcp"
            binary.write_text("binary", encoding="utf-8")
            if os.name != "nt":
                binary.chmod(0o755)
            release_e2e.verify_binary(binary)

    @unittest.skipIf(os.name == "nt", "POSIX permission bits only")
    def test_non_executable_binary_is_reported(self) -> None:
        """A release binary without the executable bit fails verification."""
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "zxcp"
            binary.write_text("binary", encoding="utf-8")
            binary.chmod(0o644)
            with self.assertRaises(ReleaseE2EError) as raised:
                release_e2e.verify_binary(binary)
        self.assertIn("not executable", str(raised.exception))


class RunReleaseE2ETests(unittest.TestCase):
    """Check the build-verify-smoke-test sequence with a mocked runner."""

    def test_successful_run_selects_the_release_binary(self) -> None:
        """A passing run builds, smokes, and tests with the binary override."""
        calls: list[tuple[list[str], dict[str, object]]] = []

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append((command, kwargs))
            return completed(command)

        with tempfile.TemporaryDirectory() as directory:
            root = make_root(directory)
            with mock.patch.object(release_e2e.subprocess, "run", side_effect=fake_run):
                result = release_e2e.run_release_e2e(root, live=False)
            binary = release_e2e.binary_path(root)

        self.assertEqual(result, 0)
        commands = [command for command, _kwargs in calls]
        self.assertEqual(commands[0], release_e2e.build_command())
        self.assertEqual(commands[1][1], "--help")
        self.assertEqual(commands[2][1], "--version")
        self.assertEqual(commands[3][1:], ["--json", "--data-dir", commands[3][3], "repo", "list"])
        self.assertEqual(commands[4], release_e2e.e2e_command())
        self.assertEqual(commands[1][0], str(binary))
        test_env = calls[4][1]["env"]
        self.assertIsInstance(test_env, dict)
        assert isinstance(test_env, dict)
        self.assertEqual(test_env["ZXCP_BIN"], str(binary))
        self.assertEqual(test_env["ZXCP_E2E_LIVE"], "0")
        for _command, kwargs in calls[:4]:
            self.assertIsNone(kwargs.get("env"))

    def test_live_flag_enables_the_live_test(self) -> None:
        """The live option sets the environment flag for the suite."""
        calls: list[tuple[list[str], dict[str, object]]] = []

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append((command, kwargs))
            return completed(command)

        with tempfile.TemporaryDirectory() as directory:
            root = make_root(directory)
            with (
                mock.patch.object(release_e2e, "supported_live_platform", return_value=True),
                mock.patch.object(release_e2e.subprocess, "run", side_effect=fake_run),
            ):
                result = release_e2e.run_release_e2e(root, live=True)

        self.assertEqual(result, 0)
        test_env = calls[-1][1]["env"]
        assert isinstance(test_env, dict)
        self.assertEqual(test_env["ZXCP_E2E_LIVE"], "1")

    def test_missing_jar_is_built_before_the_release_build(self) -> None:
        """A checkout without a bridge JAR builds it first."""
        calls: list[list[str]] = []

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append(command)
            return completed(command)

        with tempfile.TemporaryDirectory() as directory:
            root = make_root(directory, with_jar=False)
            with mock.patch.object(release_e2e.subprocess, "run", side_effect=fake_run):
                result = release_e2e.run_release_e2e(root)

        self.assertEqual(result, 0)
        self.assertEqual(calls[0], release_e2e.bridge_build_command(root))
        self.assertEqual(calls[1], release_e2e.build_command())

    def test_build_failure_stops_before_smoke_and_tests(self) -> None:
        """A failing release build is returned without further steps."""
        calls: list[list[str]] = []

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append(command)
            return completed(command, returncode=7)

        with tempfile.TemporaryDirectory() as directory:
            root = make_root(directory)
            with mock.patch.object(release_e2e.subprocess, "run", side_effect=fake_run):
                result = release_e2e.run_release_e2e(root)

        self.assertEqual(result, 7)
        self.assertEqual(calls, [release_e2e.build_command()])

    def test_missing_binary_after_build_returns_one(self) -> None:
        """A build that leaves no binary fails with the missing path."""

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            return completed(command)

        with tempfile.TemporaryDirectory() as directory:
            root = make_root(directory, with_binary=False)
            with mock.patch.object(release_e2e.subprocess, "run", side_effect=fake_run):
                result = release_e2e.run_release_e2e(root)

        self.assertEqual(result, 1)

    def test_smoke_failure_stops_before_the_suite(self) -> None:
        """A failing smoke command prevents the binary-level test run."""
        calls: list[list[str]] = []

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append(command)
            if command[-1:] == ["--version"]:
                return completed(command, returncode=5)
            return completed(command)

        with tempfile.TemporaryDirectory() as directory:
            root = make_root(directory)
            with mock.patch.object(release_e2e.subprocess, "run", side_effect=fake_run):
                result = release_e2e.run_release_e2e(root)

        self.assertEqual(result, 5)
        self.assertNotIn(release_e2e.e2e_command(), calls)

    def test_live_run_is_rejected_on_an_unsupported_platform(self) -> None:
        """A live run outside Linux x64 fails before any command runs."""
        calls: list[list[str]] = []

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append(command)
            return completed(command)

        with tempfile.TemporaryDirectory() as directory:
            root = make_root(directory)
            with (
                mock.patch.object(release_e2e.platform, "system", return_value="Darwin"),
                mock.patch.object(release_e2e.platform, "machine", return_value="arm64"),
                mock.patch.object(release_e2e.subprocess, "run", side_effect=fake_run),
            ):
                result = release_e2e.run_release_e2e(root, live=True)

        self.assertEqual(result, 1)
        self.assertEqual(calls, [])

    def test_main_passes_the_live_flag_through(self) -> None:
        """The entry point forwards the live option to the runner."""
        seen: list[bool] = []

        def fake_run_release(root: Path, live: bool = False) -> int:
            seen.append(live)
            return 3

        with mock.patch.object(release_e2e, "run_release_e2e", side_effect=fake_run_release):
            self.assertEqual(release_e2e.main([]), 3)
            self.assertEqual(release_e2e.main(["--live"]), 3)
        self.assertEqual(seen, [False, True])


if __name__ == "__main__":
    unittest.main()
