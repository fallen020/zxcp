# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests for the bridge JAR build script."""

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


def load_build_bridge() -> ModuleType:
    """Load the hyphenated build script as a module."""
    path = Path(__file__).resolve().parent.parent / "build-bridge.py"
    spec = importlib.util.spec_from_file_location("build_bridge", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load build script: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


build_bridge = load_build_bridge()
BuildBridgeError = build_bridge.BuildBridgeError


def completed(
    command: list[str], returncode: int = 0, stderr: str = ""
) -> subprocess.CompletedProcess[str]:
    """Build a completed-process result for a mocked subprocess call."""
    return subprocess.CompletedProcess(
        args=command,
        returncode=returncode,
        stdout="",
        stderr=stderr,
    )


class WrapperScriptNameTests(unittest.TestCase):
    """Check wrapper selection for each operating system."""

    def test_windows_uses_batch_wrapper(self) -> None:
        """Windows uses the batch wrapper script."""
        self.assertEqual(build_bridge.wrapper_script_name("Windows"), "gradlew.bat")

    def test_linux_uses_shell_wrapper(self) -> None:
        """Linux uses the shell wrapper script."""
        self.assertEqual(build_bridge.wrapper_script_name("Linux"), "gradlew")

    def test_macos_uses_shell_wrapper(self) -> None:
        """macOS uses the shell wrapper script."""
        self.assertEqual(build_bridge.wrapper_script_name("Darwin"), "gradlew")


class JavaVersionTests(unittest.TestCase):
    """Check Java version parsing and rejection of old versions."""

    def test_parses_current_version_output(self) -> None:
        """Version output for Java 21 and Java 25 parses to the major version."""
        self.assertEqual(
            build_bridge.parse_java_major('openjdk version "21.0.5" 2025-10-21'),
            21,
        )
        self.assertEqual(
            build_bridge.parse_java_major('openjdk version "25.0.5.1" 2026-11-17'),
            25,
        )

    def test_parses_suffixed_version_output(self) -> None:
        """Early-access version output parses to its major version."""
        self.assertEqual(
            build_bridge.parse_java_major('openjdk version "21-ea" 2026-09-15'),
            21,
        )

    def test_parses_legacy_version_output(self) -> None:
        """Legacy 1.x version output parses to the pre-9 major version."""
        self.assertEqual(build_bridge.parse_java_major('java version "1.8.0_402"'), 8)

    def test_rejects_unparseable_output(self) -> None:
        """Output without a version number has no major version."""
        self.assertIsNone(build_bridge.parse_java_major("no version here"))


class BuildBridgeTests(unittest.TestCase):
    """Check build preflight errors and a successful mocked build."""

    def test_missing_java_reports_install_guidance(self) -> None:
        """A missing Java executable fails before Gradle runs."""
        calls: list[list[str]] = []

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append(command)
            raise FileNotFoundError("java")

        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            with (
                mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(project, system="Linux")

        self.assertIn("Java 21", str(raised.exception))
        self.assertEqual(len(calls), 1)
        self.assertTrue(calls[0][0].endswith("java") or calls[0][0].endswith("java.exe"))
        self.assertEqual(calls[0][1], "-version")

    def test_too_old_java_reports_found_version(self) -> None:
        """Java below 21 fails and names the version that was found."""

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            return completed(command, stderr='openjdk version "17.0.9" 2023-10-17')

        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            with (
                mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(project, system="Linux")

        self.assertIn("17", str(raised.exception))
        self.assertIn("Java 21", str(raised.exception))

    def test_missing_wrapper_reports_missing_file(self) -> None:
        """A project without a wrapper script fails with the expected path."""

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            return completed(command, stderr='openjdk version "21.0.5" 2025-10-21')

        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            with (
                mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(project, system="Linux")

        self.assertIn("gradlew", str(raised.exception))

    def test_missing_wrapper_jar_reports_missing_file(self) -> None:
        """A project without the wrapper JAR fails with the expected path."""

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            return completed(command, stderr='openjdk version "21.0.5" 2025-10-21')

        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            (project / "gradlew").write_text("", encoding="utf-8")
            with (
                mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(project, system="Linux")

        self.assertIn("gradle-wrapper.jar", str(raised.exception))

    def test_successful_build_invokes_wrapper_for_jar_task(self) -> None:
        """A valid project builds the JAR through the wrapper task."""
        calls: list[tuple[list[str], dict[str, object]]] = []

        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            jar = project / "build" / "libs" / "bridge.jar"
            (project / "gradlew").write_text("", encoding="utf-8")
            wrapper_jar = project / "gradle" / "wrapper" / "gradle-wrapper.jar"
            wrapper_jar.parent.mkdir(parents=True)
            wrapper_jar.write_text("", encoding="utf-8")

            def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                calls.append((command, kwargs))
                if command[0].endswith("java") or command[0].endswith("java.exe"):
                    return completed(command, stderr='openjdk version "21.0.5" 2025-10-21')
                jar.parent.mkdir(parents=True, exist_ok=True)
                jar.write_text("jar", encoding="utf-8")
                return completed(command)

            with mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run):
                result = build_bridge.run_build(project, system="Linux")

        self.assertEqual(result, 0)
        self.assertEqual(len(calls), 2)
        gradle_command, gradle_kwargs = calls[1]
        self.assertEqual(gradle_command, [str(project / "gradlew"), "bridgeJar"])
        self.assertEqual(gradle_kwargs["cwd"], project)
        self.assertFalse(gradle_kwargs.get("shell", False))
        self.assertEqual(gradle_kwargs["check"], False)

    def test_java_home_takes_precedence_over_path(self) -> None:
        """JAVA_HOME points at the Java executable used for the check."""
        calls: list[list[str]] = []

        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            jar = project / "build" / "libs" / "bridge.jar"
            (project / "gradlew").write_text("", encoding="utf-8")
            wrapper_jar = project / "gradle" / "wrapper" / "gradle-wrapper.jar"
            wrapper_jar.parent.mkdir(parents=True)
            wrapper_jar.write_text("", encoding="utf-8")

            def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                calls.append(command)
                if command[0].endswith("java") or command[0].endswith("java.exe"):
                    return completed(command, stderr='openjdk version "21.0.5" 2025-10-21')
                jar.parent.mkdir(parents=True, exist_ok=True)
                jar.write_text("jar", encoding="utf-8")
                return completed(command)

            with (
                mock.patch.dict(os.environ, {"JAVA_HOME": "/opt/example-jdk"}),
                mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
            ):
                result = build_bridge.run_build(project, system="Linux")

        self.assertEqual(result, 0)
        expected_name = "java.exe" if os.name == "nt" else "java"
        expected = str(Path("/opt/example-jdk") / "bin" / expected_name)
        self.assertEqual(calls[0], [expected, "-version"])

    def test_nonzero_java_exit_is_reported_even_with_version_output(self) -> None:
        """A failing Java reports its exit code even with version-like output."""

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            return completed(
                command,
                returncode=3,
                stderr='openjdk version "21.0.5" 2025-10-21',
            )

        with (
            mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
            self.assertRaises(BuildBridgeError) as raised,
        ):
            build_bridge.check_java_major()

        self.assertIn("exit code 3", str(raised.exception))
        self.assertIn("21.0.5", str(raised.exception))

    def test_windows_invocation_executes_batch_wrapper(self) -> None:
        """A simulated Windows build executes gradlew.bat with the JAR task."""
        calls: list[list[str]] = []

        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            jar = project / "build" / "libs" / "bridge.jar"
            (project / "gradlew.bat").write_text("", encoding="utf-8")
            wrapper_jar = project / "gradle" / "wrapper" / "gradle-wrapper.jar"
            wrapper_jar.parent.mkdir(parents=True)
            wrapper_jar.write_text("", encoding="utf-8")

            def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                calls.append(command)
                if command[0].endswith("java") or command[0].endswith("java.exe"):
                    return completed(command, stderr='openjdk version "21.0.5" 2025-10-21')
                jar.parent.mkdir(parents=True, exist_ok=True)
                jar.write_text("jar", encoding="utf-8")
                return completed(command)

            with (
                mock.patch.dict(os.environ, {"JAVA_HOME": ""}),
                mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
            ):
                result = build_bridge.run_build(project, system="Windows")

        self.assertEqual(result, 0)
        comspec = os.environ.get("COMSPEC", "cmd.exe")
        self.assertEqual(
            calls[1],
            [comspec, "/c", "gradlew.bat", "bridgeJar"],
        )

    def test_gradle_failure_exit_code_propagates(self) -> None:
        """The function returns Gradle's nonzero exit code."""
        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            (project / "gradlew").write_text("", encoding="utf-8")
            wrapper_jar = project / "gradle" / "wrapper" / "gradle-wrapper.jar"
            wrapper_jar.parent.mkdir(parents=True)
            wrapper_jar.write_text("", encoding="utf-8")

            def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                if command[0].endswith("java") or command[0].endswith("java.exe"):
                    return completed(command, stderr='openjdk version "21.0.5" 2025-10-21')
                return completed(command, returncode=7)

            with mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run):
                result = build_bridge.run_build(project, system="Linux")

        self.assertEqual(result, 7)

    def test_successful_gradle_without_jar_is_an_error(self) -> None:
        """The function raises ``BuildBridgeError`` when Gradle exits zero without the JAR."""

        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            (project / "gradlew").write_text("", encoding="utf-8")
            wrapper_jar = project / "gradle" / "wrapper" / "gradle-wrapper.jar"
            wrapper_jar.parent.mkdir(parents=True)
            wrapper_jar.write_text("", encoding="utf-8")

            def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                if command[0].endswith("java") or command[0].endswith("java.exe"):
                    return completed(command, stderr='openjdk version "21.0.5" 2025-10-21')
                return completed(command)

            with (
                mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
                self.assertRaises(BuildBridgeError),
            ):
                build_bridge.run_build(project, system="Linux")

    def test_main_returns_one_and_reports_missing_java(self) -> None:
        """The entry point reports a missing Java as exit code one."""

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            raise FileNotFoundError("java")

        stderr = io.StringIO()
        with (
            mock.patch.object(build_bridge.subprocess, "run", side_effect=fake_run),
            contextlib.redirect_stderr(stderr),
        ):
            result = build_bridge.main()

        self.assertEqual(result, 1)
        self.assertIn("Java 21", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
