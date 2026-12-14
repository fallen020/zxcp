# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests for the bridge JAR build script."""

from __future__ import annotations

import contextlib
import io
import json
import os
import shlex
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from tests import load_script

build_bridge = load_script("build_bridge", "build-bridge.py")
BuildBridgeError = build_bridge.BuildBridgeError

import zxcp_ci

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
        self.assertEqual(build_bridge.parse_java_major("no version here"), None)


class BuildBridgeTests(unittest.TestCase):
    """Check build preflight errors and a successful fake build."""

    def test_missing_java_reports_install_guidance(self) -> None:
        """A missing Java executable fails before Gradle runs."""
        runner = FakeRunner(java_exit=None)
        with tempfile.TemporaryDirectory() as directory:
            project = make_project(directory)
            with (
                mock.patch.dict(os.environ, {"JAVA_HOME": "/opt/example-jdk"}),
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
            with mock.patch.dict(os.environ, {"JAVA_HOME": "/opt/example-jdk"}):
                result = build_bridge.run_build(project, windows=False, runner=runner)
        self.assertEqual(result, 0)
        expected_name = "java.exe" if os.name == "nt" else "java"
        expected = str(Path("/opt/example-jdk") / "bin" / expected_name)
        self.assertEqual(runner.steps[0].cmd, (expected, "-version"))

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
            with mock.patch.dict(os.environ, {"JAVA_HOME": ""}):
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


class SigintWrapperTests(unittest.TestCase):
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

    @unittest.skipIf(os.name == "nt", "POSIX shell script fixture")
    def test_sigint_during_java_probe_kills_child(self) -> None:
        """SIGINT during the Java probe kills it and exits 130, no orphan."""
        import subprocess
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


class TimeoutValidationTests(unittest.TestCase):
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
