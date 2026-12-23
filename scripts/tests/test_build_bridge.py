# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests for the bridge JAR build script."""

from __future__ import annotations

import contextlib
import io
import json
import os
import shlex
import signal
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Iterator
from pathlib import Path
from unittest import mock

import zxcp_ci
from tests import load_script

build_bridge = load_script("build_bridge", "build-bridge.py")
BuildBridgeError = build_bridge.BuildBridgeError

GOOD_JAVA = 'openjdk version "21.0.5" 2025-10-21'


class FakeRunner:
    """Runner simulating the java check and the Gradle build."""

    def __init__(
        self,
        *,
        java_output: str = GOOD_JAVA,
        java_exit: int | None = 0,
        java_status: str | None = None,
        gradle_exit: int = 0,
        gradle_status: str | None = None,
        create_jar: bool = True,
    ) -> None:
        """Create a fake runner.

        Args:
            java_output: Output of the java probe step.
            java_exit: Exit code of the java probe; ``None`` makes it
                an environment failure like a missing executable.
            java_status: Status override for the java step.
            gradle_exit: Exit code of the Gradle step.
            gradle_status: Status override for the Gradle step.
            create_jar: Whether a passing Gradle step writes the JAR.
        """
        self.java_output = java_output
        self.java_exit = java_exit
        self.java_status = java_status
        self.gradle_exit = gradle_exit
        self.gradle_status = gradle_status
        self.create_jar = create_jar
        self.steps: list[zxcp_ci.Step] = []

    def run(
        self,
        step: zxcp_ci.Step,
        *,
        fix: bool = False,
        timeout: float | None = None,
        on_tick: object = None,
    ) -> zxcp_ci.StepResult:
        """Return a canned result for one step.

        Args:
            step: Step to (not) run.
            fix: Ignored.
            timeout: Ignored.

        Returns:
            A StepResult simulating the step.
        """
        del fix, timeout, on_tick
        self.steps.append(step)
        if step.id == "bridge:java-check":
            if self.java_exit is None:
                return zxcp_ci.StepResult(
                    step=step,
                    status="env",
                    exit_code=None,
                    seconds=0.01,
                    output=f"{step.cmd[0]}: [Errno 2] No such file or directory",
                )
            status = self.java_status or ("pass" if self.java_exit == 0 else "fail")
            return zxcp_ci.StepResult(
                step=step,
                status=status,
                exit_code=self.java_exit,
                seconds=0.01,
                output=self.java_output,
            )
        if self.create_jar and self.gradle_exit == 0:
            jar = step.cwd / "build" / "libs" / "bridge.jar"
            jar.parent.mkdir(parents=True, exist_ok=True)
            jar.write_text("jar", encoding="utf-8")
        status = self.gradle_status or ("pass" if self.gradle_exit == 0 else "fail")
        return zxcp_ci.StepResult(
            step=step,
            status=status,
            exit_code=self.gradle_exit,
            seconds=0.01,
            output="",
        )


class ProbeRunner:
    """Runner returning one canned result for each Java probe."""

    def __init__(
        self,
        *,
        status: str = "pass",
        exit_code: int | None = 0,
        output: str = "",
    ) -> None:
        """Create a probe runner.

        Args:
            status: Status every probe result reports.
            exit_code: Exit code every probe result reports.
            output: Output every probe result carries.
        """
        self.status = status
        self.exit_code = exit_code
        self.output = output
        self.steps: list[zxcp_ci.Step] = []
        self.timeouts: list[float | None] = []

    def run(
        self,
        step: zxcp_ci.Step,
        *,
        fix: bool = False,
        timeout: float | None = None,
        on_tick: object = None,
    ) -> zxcp_ci.StepResult:
        """Record one probe and return the canned result.

        Args:
            step: Probe step being run.
            fix: Ignored.
            timeout: Recorded probe timeout.
            on_tick: Ignored.

        Returns:
            A StepResult with the canned status, exit code, and output.
        """
        del fix, on_tick
        self.steps.append(step)
        self.timeouts.append(timeout)
        return zxcp_ci.StepResult(
            step=step,
            status=self.status,
            exit_code=self.exit_code,
            seconds=0.01,
            output=self.output,
        )


def make_project(directory: str, *, windows: bool = False) -> Path:
    """Build a fake bridge project with wrapper files.

    Args:
        directory: Temporary directory for the project.
        windows: Whether to create the Windows wrapper name.

    Returns:
        The project directory.
    """
    project = Path(directory)
    (project / ("gradlew.bat" if windows else "gradlew")).write_text("", encoding="utf-8")
    wrapper_jar = project / "gradle" / "wrapper" / "gradle-wrapper.jar"
    wrapper_jar.parent.mkdir(parents=True)
    wrapper_jar.write_text("", encoding="utf-8")
    return project


def make_jdk(
    parent: Path,
    name: str,
    version: str,
    *,
    java_arch: str | None = "amd64",
    exit_code: int | None = None,
) -> Path:
    """Create a fake JDK whose ``java`` prints the given version and architecture.

    Args:
        parent: Directory to create the JDK in.
        name: JDK directory name.
        version: Version string its ``java`` prints.
        java_arch: ``os.arch`` value its ``java`` reports, or ``None`` to omit it.
        exit_code: Exit code its ``java`` returns, or ``None`` for zero.

    Returns:
        The fake JDK home.
    """
    java_home = parent / name
    java_bin = java_home / "bin" / "java"
    java_bin.parent.mkdir(parents=True)
    lines = []
    if java_arch is not None:
        lines.append(f"os.arch = {java_arch}")
    lines.append(f'openjdk version "{version}" 2025-01-01')
    script = "#!/bin/sh\n" + "".join(f"printf '%s\\n' '{line}' >&2\n" for line in lines)
    if exit_code is not None:
        script += f"exit {exit_code}\n"
    java_bin.write_text(script, encoding="utf-8")
    java_bin.chmod(0o755)
    return java_home


def jdk_java(home: Path) -> str:
    """Return the Java executable path inside a fake JDK home.

    Args:
        home: JDK home directory.

    Returns:
        Path text of its ``bin/java`` executable.
    """
    return str(home / "bin" / "java")


def make_recording_project(directory: str) -> Path:
    """Build a fake project whose Gradle wrapper records ``JAVA_HOME``.

    Args:
        directory: Temporary directory for the project.

    Returns:
        The project directory.
    """
    project = make_project(directory)
    wrapper = project / "gradlew"
    wrapper.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' \"$JAVA_HOME\" > java_home_seen.txt\n"
        "mkdir -p build/libs\n"
        "printf jar > build/libs/bridge.jar\n",
        encoding="utf-8",
    )
    wrapper.chmod(0o755)
    return project


@contextlib.contextmanager
def java_environ(overrides: dict[str, str | None]) -> Iterator[None]:
    """Patch the environment with no versioned ``JAVA_HOME_*`` variables or ``RUNNER_ARCH``.

    Args:
        overrides: Values to set; ``None`` removes the variable.

    Yields:
        Nothing, while the patched environment is active.
    """
    environ = {
        name: value
        for name, value in os.environ.items()
        if not name.startswith("JAVA_HOME_") and name != "RUNNER_ARCH"
    }
    for name, value in overrides.items():
        if value is None:
            environ.pop(name, None)
        else:
            environ[name] = value
    with mock.patch.dict(os.environ, environ, clear=True):
        yield


class IsolatedEnvironmentTestCase(unittest.TestCase):
    """Test case isolated from host Java and runner architecture variables."""

    def setUp(self) -> None:
        """Remove versioned Java homes and runner architecture for the test."""
        super().setUp()
        environ = {
            name: value
            for name, value in os.environ.items()
            if not name.startswith("JAVA_HOME_") and name != "RUNNER_ARCH"
        }
        patch = mock.patch.dict(os.environ, environ, clear=True)
        patch.start()
        self.addCleanup(patch.stop)


class JavaVersionTests(IsolatedEnvironmentTestCase):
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
        self.assertEqual(build_bridge.parse_java_major("no version here"), None)


class BuildBridgeTests(IsolatedEnvironmentTestCase):
    """Check build preflight errors and a successful fake build."""

    def test_missing_java_reports_install_guidance(self) -> None:
        """A missing Java executable fails before Gradle runs."""
        runner = FakeRunner(java_exit=None)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with (
                java_environ({"JAVA_HOME": "/opt/example-jdk"}),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(project, windows=False, runner=runner)
        self.assertIn("Java 21", str(raised.exception))
        self.assertEqual(len(runner.steps), 1)
        expected_name = "java.exe" if os.name == "nt" else "java"
        expected = str(Path("/opt/example-jdk") / "bin" / expected_name)
        self.assertEqual(runner.steps[0].cmd, (expected, "-version"))

    def test_too_old_java_reports_found_version(self) -> None:
        """Java below 21 fails and names the version that was found."""
        runner = FakeRunner(java_output='openjdk version "17.0.9" 2023-10-17')
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with self.assertRaises(BuildBridgeError) as raised:
                build_bridge.run_build(project, windows=False, runner=runner)
        self.assertIn("17", str(raised.exception))
        self.assertIn("Java 21", str(raised.exception))

    def test_missing_wrapper_reports_missing_file(self) -> None:
        """A project without a wrapper script fails with the expected path."""
        runner = FakeRunner()
        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            with self.assertRaises(BuildBridgeError) as raised:
                build_bridge.run_build(project, windows=False, runner=runner)
        self.assertIn("gradlew", str(raised.exception))
        self.assertEqual([s.id for s in runner.steps], ["bridge:java-check"])

    def test_missing_wrapper_jar_reports_missing_file(self) -> None:
        """A project without the wrapper JAR fails with the expected path."""
        runner = FakeRunner()
        with tempfile.TemporaryDirectory() as directory:
            project = Path(directory)
            (project / "gradlew").write_text("", encoding="utf-8")
            with self.assertRaises(BuildBridgeError) as raised:
                build_bridge.run_build(project, windows=False, runner=runner)
        self.assertIn("gradle-wrapper.jar", str(raised.exception))

    def test_successful_build_invokes_wrapper_for_jar_task(self) -> None:
        """A valid project builds the JAR through the wrapper task."""
        runner = FakeRunner()
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            result = build_bridge.run_build(project, windows=False, runner=runner)
        self.assertEqual(result, 0)
        self.assertEqual(len(runner.steps), 2)
        gradle_step = runner.steps[1]
        self.assertEqual(list(gradle_step.cmd), [str(project / "gradlew"), "bridgeJar"])
        self.assertEqual(gradle_step.cwd, project)

    def test_java_home_takes_precedence_over_path(self) -> None:
        """JAVA_HOME points at the Java executable used for the check."""
        runner = FakeRunner()
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with java_environ({"JAVA_HOME": "/opt/example-jdk"}):
                result = build_bridge.run_build(project, windows=False, runner=runner)
        self.assertEqual(result, 0)
        expected_name = "java.exe" if os.name == "nt" else "java"
        expected = str(Path("/opt/example-jdk") / "bin" / expected_name)
        self.assertEqual(runner.steps[0].cmd, (expected, "-version"))

    def test_windows_java_home_resolves_java_exe(self) -> None:
        """A simulated Windows JDK home resolves ``bin/java.exe``."""
        with (
            mock.patch.dict(os.environ, {"JAVA_HOME": "/opt/example-jdk"}),
            mock.patch.object(build_bridge.zxcp_ci, "is_windows", return_value=True),
        ):
            self.assertEqual(
                build_bridge.java_executable(),
                str(Path("/opt/example-jdk") / "bin" / "java.exe"),
            )

    def test_nonzero_java_exit_is_reported_even_with_version_output(self) -> None:
        """A failing Java reports its exit code even with version-like output."""
        runner = FakeRunner(java_exit=3)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with self.assertRaises(BuildBridgeError) as raised:
                build_bridge.run_build(project, windows=False, runner=runner)
        self.assertIn("exit code 3", str(raised.exception))
        self.assertIn("21.0.5", str(raised.exception))

    def test_windows_invocation_executes_batch_wrapper(self) -> None:
        """A simulated Windows build executes gradlew.bat with the JAR task."""
        runner = FakeRunner()
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory, windows=True)
            with java_environ({"JAVA_HOME": ""}):
                result = build_bridge.run_build(project, windows=True, runner=runner)
        self.assertEqual(result, 0)
        comspec = os.environ.get("COMSPEC", "cmd.exe")
        self.assertEqual(
            list(runner.steps[1].cmd),
            [comspec, "/c", "gradlew.bat", "bridgeJar"],
        )

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_verbose_java_probe_output_reaches_classifier(self) -> None:
        """Verbose mode keeps java -version stderr so a good JDK 21 passes."""
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            java_home = project / "jdk"
            java_bin = java_home / "bin" / "java"
            java_bin.parent.mkdir(parents=True)
            java_bin.write_text(
                "#!/bin/sh\nprintf '%s\\n' 'openjdk version \"21.0.5\" 2025-10-21' >&2\n",
                encoding="utf-8",
            )
            java_bin.chmod(0o755)
            wrapper = project / "gradlew"
            wrapper.write_text(
                "#!/bin/sh\n"
                "mkdir -p build/libs\n"
                "printf jar > build/libs/bridge.jar\n"
                "printf '%s\\n' gradle-streamed\n",
                encoding="utf-8",
            )
            wrapper.chmod(0o755)
            out, err = io.StringIO(), io.StringIO()
            with (
                mock.patch.dict(os.environ, {"JAVA_HOME": str(java_home)}),
                contextlib.redirect_stdout(out),
                contextlib.redirect_stderr(err),
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(verbose=True),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            self.assertEqual(result, 0)
            self.assertIn('openjdk version "21.0.5"', err.getvalue())
            self.assertIn("gradle-streamed", out.getvalue())

    def test_gradle_failure_clamps_to_one_and_shows_raw_code(self) -> None:
        """Gradle failure returns one; its raw code stays in the error line."""
        runner = FakeRunner(gradle_exit=7, create_jar=False)
        stderr = io.StringIO()
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with contextlib.redirect_stderr(stderr):
                result = build_bridge.run_build(project, windows=False, runner=runner)
        self.assertEqual(result, 1)
        self.assertIn("Gradle exited with code 7", stderr.getvalue())

    def test_successful_gradle_without_jar_is_an_error(self) -> None:
        """The function raises when Gradle exits zero without the JAR."""
        runner = FakeRunner(create_jar=False)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with self.assertRaises(BuildBridgeError):
                build_bridge.run_build(project, windows=False, runner=runner)

    def test_gradle_timeout_is_an_environment_error(self) -> None:
        """A timed-out Gradle step raises the timeout env error."""
        runner = FakeRunner(gradle_status="timeout", create_jar=False)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with self.assertRaises(BuildBridgeError) as raised:
                build_bridge.run_build(project, windows=False, runner=runner, timeout=0.3)
        self.assertIn("timed out", str(raised.exception))

    def test_json_mode_summary_and_no_bare_stdout(self) -> None:
        """JSON mode emits start/end/summary and keeps stdout pure JSON."""

        runner = FakeRunner()
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            result = build_bridge.run_build(
                project, windows=False, runner=runner, reporter=reporter
            )
        self.assertEqual(result, 0)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual([e["event"] for e in events], ["start", "end", "start", "end", "summary"])
        self.assertEqual(events[0]["id"], "bridge:java-check")
        self.assertEqual(events[-1]["event"], "summary")
        self.assertIn("Built", err.getvalue())

    def test_bad_java_version_fails_step_end_and_summarises(self) -> None:
        """Java 17 fails the Java step end and summary, never a passing end."""
        runner = FakeRunner(java_output='openjdk version "17.0.9" 2023-10-17')
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with self.assertRaises(BuildBridgeError):
                build_bridge.run_build(project, windows=False, runner=runner, reporter=reporter)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual([event["event"] for event in events], ["start", "end", "summary"])
        self.assertEqual(events[1]["id"], "bridge:java-check")
        self.assertEqual(events[1]["status"], "env")
        self.assertEqual(events[-1]["exit"], 3)
        self.assertEqual([step.id for step in runner.steps], ["bridge:java-check"])

    def test_missing_jar_fails_gradle_step_end_and_summarises(self) -> None:
        """A Gradle run without the JAR fails its step end and summary, never pass."""
        runner = FakeRunner(create_jar=False)
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with self.assertRaises(BuildBridgeError):
                build_bridge.run_build(project, windows=False, runner=runner, reporter=reporter)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(
            [event["event"] for event in events], ["start", "end", "start", "end", "summary"]
        )
        self.assertEqual(events[1]["status"], "pass")
        self.assertEqual(events[3]["id"], "bridge:gradle")
        self.assertEqual(events[3]["status"], "env")
        self.assertEqual(events[-1]["exit"], 3)

    def test_good_java_and_jar_keep_passing_event_order(self) -> None:
        """A good JDK and JAR keep start/pass events then a passing summary."""
        runner = FakeRunner()
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            result = build_bridge.run_build(
                project, windows=False, runner=runner, reporter=reporter
            )
        self.assertEqual(result, 0)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(
            [event["event"] for event in events], ["start", "end", "start", "end", "summary"]
        )
        self.assertEqual([events[1]["status"], events[3]["status"]], ["pass", "pass"])
        self.assertEqual(events[-1]["exit"], 0)

    def test_built_line_prints_before_verdict(self) -> None:
        """The Built line precedes the summary verdict in plain output."""
        runner = FakeRunner()
        out = io.StringIO()
        reporter = zxcp_ci.PlainReporter(out=out, err=io.StringIO())
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            result = build_bridge.run_build(
                project, windows=False, runner=runner, reporter=reporter
            )
        self.assertEqual(result, 0)
        text = out.getvalue()
        self.assertIn("bridge", text)
        self.assertLess(text.index("Built"), text.index("SUMMARY"))

    def test_main_returns_env_and_reports_missing_java(self) -> None:
        """The entry point reports a missing Java as an environment failure."""
        stderr = io.StringIO()
        with (
            mock.patch.object(
                build_bridge,
                "run_build",
                side_effect=BuildBridgeError("Java 21 or newer is required"),
            ),
            contextlib.redirect_stderr(stderr),
        ):
            result = build_bridge.main([])
        self.assertEqual(result, 3)
        self.assertIn("Java 21", stderr.getvalue())

    def test_main_returns_run_build_process_code(self) -> None:
        """The entry point passes through run_build's process code unchanged."""
        for code in (0, 1, 130):
            with self.subTest(code=code):
                stderr = io.StringIO()
                with (
                    mock.patch.object(build_bridge, "run_build", return_value=code),
                    contextlib.redirect_stderr(stderr),
                ):
                    result = build_bridge.main([])
                self.assertEqual(result, code)
                self.assertNotIn("Gradle exited with code", stderr.getvalue())


class JavaProbeTests(IsolatedEnvironmentTestCase):
    """Check Java probe failure handling."""

    def test_probe_timeout_returns_none(self) -> None:
        """A timed-out Java probe is treated as unavailable."""
        runner = ProbeRunner(status="timeout", exit_code=None)
        self.assertIsNone(build_bridge._probe_java("java", runner))
        self.assertEqual(runner.timeouts, [10])
        self.assertEqual(runner.steps[0].cmd, ("java", "-XshowSettings:properties", "-version"))

    def test_probe_nonzero_exit_returns_none(self) -> None:
        """A Java executable exiting non-zero is treated as unavailable."""
        runner = ProbeRunner(
            status="fail", exit_code=1, output='openjdk version "21.0.5" 2025-10-21'
        )
        self.assertIsNone(build_bridge._probe_java("java", runner))

    def test_probe_missing_executable_returns_none(self) -> None:
        """A missing Java executable is treated as unavailable."""
        runner = ProbeRunner(status="env", exit_code=None, output="java: not found")
        self.assertIsNone(build_bridge._probe_java("java", runner))

    def test_probe_unparseable_output_returns_none(self) -> None:
        """Output without a version number is treated as unavailable."""
        runner = ProbeRunner(output="no version here")
        self.assertIsNone(build_bridge._probe_java("java", runner))

    def test_probe_parses_major_and_architecture(self) -> None:
        """A passing probe returns the parsed major and lowercased arch."""
        runner = ProbeRunner(output='os.arch = AMD64\nopenjdk version "21.0.5" 2025-10-21')
        self.assertEqual(build_bridge._probe_java("java", runner), (21, "amd64"))


class JavaHomeFallbackTests(IsolatedEnvironmentTestCase):
    """Check fallback to a versioned JDK when the current Java is too old."""

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_old_java_home_falls_back_to_versioned_jdk21(self) -> None:
        """An old JAVA_HOME gives way to JAVA_HOME_21_X64 for both steps."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            new_home = make_jdk(parent, "jdk21", "21.0.5")
            with java_environ({"JAVA_HOME": str(old_home), "JAVA_HOME_21_X64": str(new_home)}):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
                self.assertEqual(os.environ["JAVA_HOME"], str(old_home))
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(new_home))

    def test_relative_versioned_java_home_is_resolved(self) -> None:
        """A relative versioned JDK home is resolved to an absolute path."""
        runner = ProbeRunner()
        with (
            java_environ({"JAVA_HOME": "/opt/old-jdk", "JAVA_HOME_21_X64": "relative/jdk21"}),
            mock.patch.object(
                build_bridge, "_probe_java", side_effect=[(11, "amd64"), (21, "amd64")]
            ),
        ):
            selected = build_bridge._select_java_home(runner)
        self.assertEqual(selected, os.path.abspath("relative/jdk21"))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_old_java_home_prefers_highest_versioned_jdk(self) -> None:
        """The highest suitable versioned JDK wins over a lower one."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            jdk21 = make_jdk(parent, "jdk21", "21.0.5")
            jdk25 = make_jdk(parent, "jdk25", "25.0.1")
            with java_environ(
                {
                    "JAVA_HOME": str(old_home),
                    "JAVA_HOME_21_X64": str(jdk21),
                    "JAVA_HOME_25_X64": str(jdk25),
                    "JAVA_HOME_25_ARM64": str(parent / "jdk-missing"),
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(jdk25))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_valid_java_home_preferred_over_versioned_jdk(self) -> None:
        """A suitable JAVA_HOME wins over a newer versioned fallback."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            primary = make_jdk(parent, "jdk21", "21.0.5")
            fallback = make_jdk(parent, "jdk25", "25.0.1")
            with java_environ({"JAVA_HOME": str(primary), "JAVA_HOME_25_X64": str(fallback)}):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(primary))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_no_suitable_jdk_keeps_old_java_error(self) -> None:
        """With no suitable fallback, the old Java error is reported unchanged."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            lying_home = make_jdk(parent, "jdk17", "17.0.9")
            with (
                java_environ(
                    {
                        "JAVA_HOME": str(old_home),
                        "JAVA_HOME_21_X64": str(parent / "jdk-missing"),
                        "JAVA_HOME_25_X64": str(lying_home),
                    }
                ),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            self.assertFalse((project / "java_home_seen.txt").exists())
        self.assertIn("Java 11 was found", str(raised.exception))
        self.assertIn("Install a JDK 21 or newer", str(raised.exception))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_unset_java_home_falls_back_to_versioned_jdk(self) -> None:
        """An unset JAVA_HOME with an old PATH Java falls back the same way."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            new_home = make_jdk(parent, "jdk21", "21.0.5")
            path_value = os.pathsep.join([str(old_home / "bin"), os.environ.get("PATH", "")])
            with java_environ(
                {
                    "JAVA_HOME": None,
                    "JAVA_HOME_21_ARM64": str(new_home),
                    "PATH": path_value,
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
                self.assertNotIn("JAVA_HOME", os.environ)
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(new_home))

    def test_unset_java_home_keeps_path_java(self) -> None:
        """With no JAVA_HOME and no fallback, bare ``java`` is checked."""
        runner = FakeRunner()
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with java_environ({"JAVA_HOME": None}):
                result = build_bridge.run_build(project, windows=False, runner=runner)
        self.assertEqual(result, 0)
        self.assertEqual(runner.steps[0].cmd, ("java", "-version"))

    def test_unset_java_home_without_java_keeps_error(self) -> None:
        """With no JAVA_HOME and no Java, the missing-Java error is unchanged."""
        runner = FakeRunner(java_exit=None)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with (
                java_environ({"JAVA_HOME": None}),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(project, windows=False, runner=runner)
        self.assertIn("Java 21", str(raised.exception))
        self.assertEqual(len(runner.steps), 1)
        self.assertEqual(runner.steps[0].cmd, ("java", "-version"))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_incompatible_arch_fallback_is_skipped(self) -> None:
        """A JDK reporting the wrong architecture is skipped on a known runner."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            arm_home = make_jdk(parent, "jdk25-arm", "25.0.1", java_arch="aarch64")
            compatible = make_jdk(parent, "jdk21", "21.0.5")
            with java_environ(
                {
                    "JAVA_HOME": str(old_home),
                    "JAVA_HOME_25_ARM64": str(arm_home),
                    "JAVA_HOME_21_X64": str(compatible),
                    "RUNNER_ARCH": "X64",
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(compatible))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_arm64_runner_accepts_jdk_reporting_arm64(self) -> None:
        """An ARM64 runner accepts a JDK that reports a compatible ``os.arch``."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11", java_arch="aarch64")
            arm_home = make_jdk(parent, "jdk21", "21.0.5", java_arch="aarch64")
            with java_environ(
                {
                    "JAVA_HOME": str(old_home),
                    "JAVA_HOME_21_X64": str(arm_home),
                    "RUNNER_ARCH": "ARM64",
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(arm_home))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_highest_compatible_fallback_is_selected(self) -> None:
        """The highest compatible versioned JDK wins when the runner arch is known."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            jdk21 = make_jdk(parent, "jdk21", "21.0.5")
            jdk25 = make_jdk(parent, "jdk25", "25.0.1")
            with java_environ(
                {
                    "JAVA_HOME": str(old_home),
                    "JAVA_HOME_21_X64": str(jdk21),
                    "JAVA_HOME_25_X64": str(jdk25),
                    "RUNNER_ARCH": "X64",
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(jdk25))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_unknown_runner_arch_keeps_unfiltered_fallback(self) -> None:
        """Without runner architecture information any verified JDK is accepted."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            arm_home = make_jdk(parent, "jdk21-arm", "21.0.5", java_arch="aarch64")
            with java_environ(
                {
                    "JAVA_HOME": str(old_home),
                    "JAVA_HOME_21_X64": str(arm_home),
                    "RUNNER_ARCH": None,
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(arm_home))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_incompatible_only_fallback_keeps_old_java_error(self) -> None:
        """No compatible fallback keeps the original old-Java failure."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            arm_home = make_jdk(parent, "jdk21-arm", "21.0.5", java_arch="aarch64")
            with (
                java_environ(
                    {
                        "JAVA_HOME": str(old_home),
                        "JAVA_HOME_21_X64": str(arm_home),
                        "RUNNER_ARCH": "X64",
                    }
                ),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            self.assertFalse((project / "java_home_seen.txt").exists())
        self.assertIn("Java 11 was found", str(raised.exception))
        self.assertIn("Install a JDK 21 or newer", str(raised.exception))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_failed_fallback_probe_keeps_old_java_error(self) -> None:
        """A non-zero fallback probe does not hide the original Java error."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            failing = make_jdk(parent, "jdk21-fail", "21.0.5", exit_code=1)
            with (
                java_environ(
                    {
                        "JAVA_HOME": str(old_home),
                        "JAVA_HOME_21_X64": str(failing),
                        "RUNNER_ARCH": "X64",
                    }
                ),
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            self.assertFalse((project / "java_home_seen.txt").exists())
        self.assertIn("Java 11 was found", str(raised.exception))
        self.assertIn("Install a JDK 21 or newer", str(raised.exception))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_incompatible_current_java_falls_back_to_compatible_jdk(self) -> None:
        """A new enough current Java with the wrong architecture yields to a compatible JDK."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            current = make_jdk(parent, "jdk25-arm", "25.0.1", java_arch="aarch64")
            fallback = make_jdk(parent, "jdk21", "21.0.5")
            with java_environ(
                {
                    "JAVA_HOME": str(current),
                    "JAVA_HOME_21_X64": str(fallback),
                    "RUNNER_ARCH": "X64",
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(fallback))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_failed_current_probe_falls_back_to_valid_jdk(self) -> None:
        """A current Java that cannot be probed still yields to a valid fallback."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            current = make_jdk(parent, "jdk-broken", "21.0.5", exit_code=1)
            fallback = make_jdk(parent, "jdk21", "21.0.5")
            with java_environ(
                {
                    "JAVA_HOME": str(current),
                    "JAVA_HOME_21_X64": str(fallback),
                    "RUNNER_ARCH": "X64",
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(fallback))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_malformed_versioned_names_are_ignored(self) -> None:
        """Only known runner suffixes count as fallback variables."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            valid = make_jdk(parent, "jdk21", "21.0.5")
            with (
                java_environ(
                    {
                        "JAVA_HOME": str(old_home),
                        "JAVA_HOME_21_FOO": str(valid),
                        "JAVA_HOME_21_": str(valid),
                        "JAVA_HOME_X64": str(valid),
                    }
                ),
                mock.patch.object(
                    build_bridge, "_probe_java", wraps=build_bridge._probe_java
                ) as probe,
                self.assertRaises(BuildBridgeError) as raised,
            ):
                build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            self.assertFalse((project / "java_home_seen.txt").exists())
        probe.assert_not_called()
        self.assertIn("Java 11 was found", str(raised.exception))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_lowercase_macos_suffix_is_accepted(self) -> None:
        """The lowercase macOS ``arm64`` suffix is a valid versioned variable."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            arm_home = make_jdk(parent, "jdk21", "21.0.5", java_arch="aarch64")
            with java_environ(
                {
                    "JAVA_HOME": str(old_home),
                    "JAVA_HOME_21_arm64": str(arm_home),
                    "RUNNER_ARCH": "ARM64",
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(arm_home))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_duplicate_homes_are_probed_once(self) -> None:
        """Two variables pointing at one JDK probe it only once, and never the current home."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            shared = make_jdk(parent, "jdk21", "21.0.5")
            with (
                java_environ(
                    {
                        "JAVA_HOME": str(old_home),
                        "JAVA_HOME_25_X86": str(old_home),
                        "JAVA_HOME_21_X64": str(shared),
                        "JAVA_HOME_25_ARM64": str(shared) + os.sep,
                        "RUNNER_ARCH": "X64",
                    }
                ),
                mock.patch.object(
                    build_bridge, "_probe_java", wraps=build_bridge._probe_java
                ) as probe,
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(os.path.normpath(seen.strip()), str(shared))
        self.assertEqual(
            [call.args[0] for call in probe.call_args_list],
            [
                jdk_java(old_home),
                jdk_java(shared),
            ],
        )

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_lying_declared_versions_use_verified_major(self) -> None:
        """The verified major wins: a JDK declared 21 reporting 25 beats declared 25 reporting 21."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            actual21 = make_jdk(parent, "actual21", "21.0.5")
            actual25 = make_jdk(parent, "actual25", "25.0.1")
            with java_environ(
                {
                    "JAVA_HOME": str(old_home),
                    "JAVA_HOME_25_X64": str(actual21),
                    "JAVA_HOME_21_X64": str(actual25),
                    "RUNNER_ARCH": "X64",
                }
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(actual25))

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixtures")
    def test_below_min_declared_candidate_is_not_probed(self) -> None:
        """A candidate declared below the minimum is filtered before probing."""
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            project = make_recording_project(directory)
            old_home = make_jdk(parent, "jdk11", "11.0.11")
            jdk21 = make_jdk(parent, "jdk21", "21.0.5")
            hidden = make_jdk(parent, "jdk25", "25.0.1")
            with (
                java_environ(
                    {
                        "JAVA_HOME": str(old_home),
                        "JAVA_HOME_17_X64": str(hidden),
                        "JAVA_HOME_21_X64": str(jdk21),
                        "RUNNER_ARCH": "X64",
                    }
                ),
                mock.patch.object(
                    build_bridge, "_probe_java", wraps=build_bridge._probe_java
                ) as probe,
            ):
                result = build_bridge.run_build(
                    project,
                    windows=False,
                    runner=zxcp_ci.SubprocessRunner(),
                    reporter=zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO()),
                )
            seen = (project / "java_home_seen.txt").read_text(encoding="utf-8")
        self.assertEqual(result, 0)
        self.assertEqual(seen.strip(), str(jdk21))
        self.assertNotIn(jdk_java(hidden), [call.args[0] for call in probe.call_args_list])


class SigintWrapperTests(IsolatedEnvironmentTestCase):
    """Check build-bridge SIGINT kills the Java probe and exits 130."""

    def test_gradle_cancelled_returns_130(self) -> None:
        """A cancelled Gradle step surfaces as 130 from run_build."""
        runner = FakeRunner(gradle_status="cancelled", gradle_exit=None, create_jar=False)  # type: ignore[arg-type]
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            result = build_bridge.run_build(project, windows=False, runner=runner)
        self.assertEqual(result, 130)

    def test_wrapper_exit_130_without_cancellation_is_a_failure(self) -> None:
        """A wrapper exiting 130 on its own is a fail, not a cancellation."""
        runner = FakeRunner(gradle_exit=130, create_jar=False)
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        stderr = io.StringIO()
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with contextlib.redirect_stderr(stderr):
                result = build_bridge.run_build(
                    project, windows=False, runner=runner, reporter=reporter
                )
        self.assertEqual(result, 1)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(events[3]["id"], "bridge:gradle")
        self.assertEqual(events[3]["status"], "fail")
        self.assertEqual(events[3]["exit"], 130)
        self.assertEqual(events[-1]["exit"], 1)
        self.assertEqual(events[-1]["counts"]["fail"], 1)
        self.assertEqual(events[-1]["counts"]["cancelled"], 0)
        self.assertIn("Gradle exited with code 130", stderr.getvalue())

    def test_wrapper_exit_130_with_cancellation_is_cancelled(self) -> None:
        """A 130 recorded as cancelled stays cancelled and exits 130."""
        runner = FakeRunner(gradle_status="cancelled", gradle_exit=130, create_jar=False)
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        stderr = io.StringIO()
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with contextlib.redirect_stderr(stderr):
                result = build_bridge.run_build(
                    project, windows=False, runner=runner, reporter=reporter
                )
        self.assertEqual(result, 130)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(events[3]["id"], "bridge:gradle")
        self.assertEqual(events[3]["status"], "cancelled")
        self.assertEqual(events[-1]["exit"], 130)
        self.assertEqual(events[-1]["counts"]["cancelled"], 1)
        self.assertNotIn("Gradle exited with code 130", stderr.getvalue())

    def test_ctrl_c_between_java_and_gradle_is_summarised(self) -> None:
        """Ctrl-C after the Java check and before Gradle returns 130 with a summary."""
        runner = FakeRunner()
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with mock.patch.object(build_bridge, "require_wrapper", side_effect=KeyboardInterrupt):
                result = build_bridge.run_build(
                    project, windows=False, runner=runner, reporter=reporter
                )
        self.assertEqual(result, 130)
        self.assertEqual([step.id for step in runner.steps], ["bridge:java-check"])
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(
            [event["event"] for event in events], ["start", "end", "start", "end", "summary"]
        )
        self.assertEqual(events[1]["id"], "bridge:java-check")
        self.assertEqual(events[1]["status"], "pass")
        self.assertEqual(events[3]["id"], "bridge:gradle")
        self.assertEqual(events[3]["status"], "cancelled")
        self.assertEqual(events[-1]["exit"], 130)

    def test_ctrl_c_during_fallback_selection_is_summarised(self) -> None:
        """Ctrl-C while selecting a fallback JDK reports cancelled and exits 130."""
        runner = FakeRunner()
        runner.kill_active = mock.Mock()
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        original_handler = signal.getsignal(signal.SIGINT)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with (
                java_environ({"JAVA_HOME": "/opt/old-jdk"}),
                mock.patch.object(
                    build_bridge, "_select_java_home", side_effect=KeyboardInterrupt
                ),
            ):
                result = build_bridge.run_build(
                    project, windows=False, runner=runner, reporter=reporter
                )
                self.assertEqual(os.environ["JAVA_HOME"], "/opt/old-jdk")
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(result, 130)
        self.assertEqual(runner.steps, [])
        self.assertEqual([event["event"] for event in events], ["start", "end", "summary"])
        self.assertEqual(events[1]["id"], "bridge:java-check")
        self.assertEqual(events[1]["status"], "cancelled")
        self.assertEqual(events[-1]["exit"], 130)
        self.assertEqual(events[-1]["counts"]["cancelled"], 1)
        runner.kill_active.assert_called_once_with()
        self.assertEqual(signal.getsignal(signal.SIGINT), original_handler)

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixture")
    def test_sigint_during_fallback_probe_kills_child(self) -> None:
        """SIGINT during a fallback JDK probe kills it and exits 130, no orphan."""
        import time

        scripts_dir = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            started = home / "fallback started.txt"
            marker = home / "fallback finished.txt"
            release = home / "fallback release.txt"
            pid_file = home / "fallback pid.txt"
            old_home = make_jdk(home, "old-jdk", "11.0.11")
            slow_home = home / "slow-jdk"
            slow_java = slow_home / "bin" / "java"
            slow_java.parent.mkdir(parents=True)
            slow_java.write_text(
                "#!/bin/sh\n"
                f"echo $$ > {shlex.quote(str(pid_file))}\n"
                f": > {shlex.quote(str(started))}\n"
                "i=0\n"
                f"while [ ! -e {shlex.quote(str(release))} ] && [ $i -lt 200 ]; do\n"
                "  sleep 0.1\n"
                "  i=$((i+1))\n"
                "done\n"
                f": > {shlex.quote(str(marker))}\n"
                "printf '%s\\n' 'os.arch = amd64' >&2\n"
                "printf '%s\\n' 'openjdk version \"21.0.5\" 2025-10-21' >&2\n",
                encoding="utf-8",
            )
            slow_java.chmod(0o755)
            env = {
                name: value
                for name, value in os.environ.items()
                if not name.startswith("JAVA_HOME_") and name != "RUNNER_ARCH"
            }
            env.update(
                {
                    "JAVA_HOME": str(old_home),
                    "JAVA_HOME_21_X64": str(slow_home),
                    "RUNNER_ARCH": "X64",
                }
            )
            driver = subprocess.Popen(
                [sys.executable, str(scripts_dir / "build-bridge.py"), "--format", "plain"],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                env=env,
            )
            try:
                deadline = time.monotonic() + 10
                while not started.exists() and time.monotonic() < deadline:
                    time.sleep(0.05)
                self.assertTrue(started.exists())
                driver.send_signal(signal.SIGINT)
                output, _ = driver.communicate(timeout=10)
            finally:
                if driver.poll() is None:
                    driver.kill()
            self.assertEqual(driver.returncode, 130)
            self.assertIn("SUMMARY", output)
            self.assertNotIn("Traceback", output)
            release.touch()
            pid = int(pid_file.read_text(encoding="utf-8"))
            for _ in range(200):
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
            self.assertFalse(marker.exists())

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixture")
    def test_sigint_during_java_probe_kills_child(self) -> None:
        """SIGINT during the Java probe kills it and exits 130, no orphan."""
        import time

        scripts_dir = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            marker = home / "java finished.txt"
            started = home / "java started.txt"
            ready = home / "ready.txt"
            java_home = home / "jdk"
            java_bin = java_home / "bin" / "java"
            java_bin.parent.mkdir(parents=True)
            java_bin.write_text(
                "#!/bin/sh\n"
                f": > {shlex.quote(str(started))}\n"
                "sleep 1.5\n"
                f": > {shlex.quote(str(marker))}\n",
                encoding="utf-8",
            )
            java_bin.chmod(0o755)
            driver_code = (
                "import os, sys\n"
                f"sys.path.insert(0, {str(scripts_dir)!r})\n"
                f"os.environ['JAVA_HOME'] = {str(java_home)!r}\n"
                "import importlib.util\n"
                "from pathlib import Path\n"
                f"spec = importlib.util.spec_from_file_location('bb', "
                f"{str(scripts_dir / 'build-bridge.py')!r})\n"
                "mod = importlib.util.module_from_spec(spec)\n"
                "sys.modules['bb'] = mod\n"
                "spec.loader.exec_module(mod)\n"
                f"Path({str(ready)!r}).write_text('ready')\n"
                "code = mod.main(['--format', 'plain'])\n"
                "print('CODE', code, flush=True)\n"
                "sys.exit(code)\n"
            )
            driver = subprocess.Popen(
                [sys.executable, "-c", driver_code],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
            )
            try:
                deadline = time.monotonic() + 10
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(0.05)
                self.assertTrue(ready.exists())
                deadline = time.monotonic() + 10
                while (
                    not started.exists() and driver.poll() is None and time.monotonic() < deadline
                ):
                    time.sleep(0.05)
                self.assertTrue(started.exists())
                driver.send_signal(2)  # SIGINT
                output, _ = driver.communicate(timeout=10)
            finally:
                if driver.poll() is None:
                    driver.kill()
            self.assertEqual(driver.returncode, 130)
            self.assertIn("CODE 130", output)
            self.assertIn("SUMMARY", output)
            self.assertNotIn("Traceback", output)
            time.sleep(2.0)
            self.assertFalse(marker.exists())


class TimeoutValidationTests(IsolatedEnvironmentTestCase):
    """Check --timeout rejects non-finite and non-positive values."""

    def test_build_bridge_timeout_validation(self) -> None:
        """build-bridge rejects nan/inf/0/negative timeouts with exit 2."""
        for value in ("nan", "inf", "-inf", "0", "-1"):
            with self.subTest(value=value):
                with self.assertRaises(SystemExit) as raised:
                    build_bridge.main([f"--timeout={value}"])
                self.assertEqual(raised.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
