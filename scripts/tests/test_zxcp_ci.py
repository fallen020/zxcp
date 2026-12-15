# SPDX-License-Identifier: GPL-3.0-or-later

"""Tests for the shared gate and build helpers."""

from __future__ import annotations

import contextlib
import io
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from typing import Self
from unittest import mock

import zxcp_ci
from tests import FakeRunner
from zxcp_ci import Step, StepResult


class FakeStream(io.StringIO):
    """String stream with a controllable TTY flag."""

    def __init__(self, tty: bool = False) -> None:
        """Create a stream.

        Args:
            tty: Value returned by ``isatty``.
        """
        super().__init__()
        self._tty = tty

    def isatty(self) -> bool:
        """Return the configured TTY flag.

        Returns:
            The configured flag.
        """
        return self._tty


class FakeChildProcess:
    """Fake ``Popen`` child driven by a bounded latch callback."""

    _next_pid = 430000

    def __init__(
        self,
        *,
        output: str = "",
        on_communicate: object = None,
    ) -> None:
        """Create a fake child.

        Args:
            output: Text returned by the default ``communicate``.
            on_communicate: Callable taking the 1-based call number.
        """
        FakeChildProcess._next_pid += 1
        self.pid = FakeChildProcess._next_pid
        self.returncode: int | None = None
        self.stdout = None
        self._output = output
        self._on_communicate = on_communicate
        self.communicate_calls = 0

    def communicate(self, timeout: float | None = None) -> tuple[str, None]:
        """Return canned output, or delegate to the latch callback."""
        self.communicate_calls += 1
        if self.communicate_calls > 5:
            raise AssertionError("fake child communicate called unboundedly")
        if callable(self._on_communicate):
            return self._on_communicate(self.communicate_calls)  # type: ignore[operator]
        if self.returncode is None:
            self.returncode = 0
        return (self._output, None)

    def wait(self, timeout: float | None = None) -> int:
        """Return the canned exit code immediately."""
        if self.returncode is None:
            self.returncode = 0
        return self.returncode

    def kill(self) -> None:
        """Mark the fake child killed."""
        self.returncode = -9


class BlockedStream:
    """Binary stream whose reads block until the test pushes a chunk."""

    def __init__(self) -> None:
        """Create a stream with no chunks available."""
        self._condition = threading.Condition()
        self._chunks: list[bytes] = []
        self._closed = False
        self._reads = 0
        self.second_read = threading.Event()

    def read1(self, size: int = -1) -> bytes:
        """Return the next pushed chunk, blocking while none is available.

        Args:
            size: Ignored; pushed chunks are returned whole.

        Returns:
            The next chunk, or ``b""`` once closed and drained.
        """
        with self._condition:
            self._reads += 1
            if self._reads >= 2:
                self.second_read.set()
            while not self._chunks and not self._closed:
                self._condition.wait()
            if self._chunks:
                return self._chunks.pop(0)
            return b""

    def read(self, size: int = -1) -> bytes:
        """Return the next pushed chunk, like ``read1``.

        Args:
            size: Ignored; pushed chunks are returned whole.

        Returns:
            The next chunk, or ``b""`` once closed and drained.
        """
        return self.read1(size)

    def push(self, chunk: bytes) -> None:
        """Make one chunk available to the reader.

        Args:
            chunk: Bytes the next read returns.
        """
        with self._condition:
            self._chunks.append(chunk)
            self._condition.notify_all()

    def close(self) -> None:
        """End the stream once pushed chunks are drained."""
        with self._condition:
            self._closed = True
            self._condition.notify_all()


class SignallingLock:
    """Lock wrapper signalling when a thread tries to acquire the real lock."""

    def __init__(self, lock: threading.Lock) -> None:
        """Wrap ``lock``, signalling acquisition attempts.

        Args:
            lock: Real lock to acquire on entry.
        """
        self._lock = lock
        self.attempted = threading.Event()

    def __enter__(self) -> Self:
        """Signal the attempt, then acquire the real lock.

        Returns:
            This wrapper.
        """
        self.attempted.set()
        self._lock.acquire()
        return self

    def __exit__(self, *_args: object) -> None:
        """Release the real lock."""
        self._lock.release()


class BlockingRunner:
    """Fake runner whose step blocks until released or killed."""

    def __init__(self) -> None:
        """Create a runner with no step started and nothing released."""
        self.started = threading.Event()
        self.release = threading.Event()
        self.killed = False

    def run(
        self,
        step: Step,
        *,
        fix: bool = False,
        timeout: float | None = None,
        on_tick: object = None,
    ) -> StepResult:
        """Block until released, then report a pass.

        Args:
            step: Step to run.
            fix: Ignored.
            timeout: Ignored.
            on_tick: Ignored.

        Returns:
            A passing result for the step.
        """
        self.started.set()
        self.release.wait(timeout=30)
        return StepResult(step=step, status="pass", exit_code=0, seconds=0.0, output="")

    def kill_active(self) -> None:
        """Record the kill and release the blocked step."""
        self.killed = True
        self.release.set()


def make_step(step_id: str = "a:b", **kwargs: object) -> Step:
    """Build a step for tests.

    Args:
        step_id: Step identifier.
        kwargs: Extra Step fields.

    Returns:
        A step with a harmless command.
    """
    return Step(id=step_id, cmd=("true",), cwd=Path("repo"), **kwargs)  # type: ignore[arg-type]


class RunStepsTests(unittest.TestCase):
    """Check the shared single-loop step runner."""

    def test_stop_on_first_failure_skips_rest_and_clamps(self) -> None:
        """Failure stops the run; process code clamps but raw stays."""
        steps = [make_step("a:one"), make_step("a:two"), make_step("a:three")]
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.PlainReporter(out=out, err=err)
        results, code = zxcp_ci.run_steps(steps, FakeRunner({"a:two": 7}), reporter)
        self.assertEqual([r.status for r in results], ["pass", "fail", "skip"])
        self.assertEqual(code, 1)
        self.assertEqual(results[1].exit_code, 7)
        self.assertIn("exit=7", out.getvalue())

    def test_keep_going_runs_after_failure(self) -> None:
        """Keep-going runs every step despite a failure."""
        steps = [make_step("a:one"), make_step("a:two")]
        reporter = zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO())
        results, code = zxcp_ci.run_steps(
            steps, FakeRunner({"a:one": 3}), reporter, keep_going=True
        )
        self.assertEqual([r.status for r in results], ["fail", "pass"])
        self.assertEqual(code, 1)

    def test_env_status_maps_to_exit_3(self) -> None:
        """Environment failures clamp the process code to three."""
        result = zxcp_ci.StepResult(
            step=make_step("a:env"), status="env", exit_code=None, seconds=0.0
        )
        self.assertEqual(zxcp_ci.process_exit_code([result]), 3)

    def test_fix_flag_reaches_runner(self) -> None:
        """The fix flag is passed through to the runner."""
        runner = FakeRunner()
        reporter = zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO())
        zxcp_ci.run_steps([make_step()], runner, reporter, fix=True)
        self.assertEqual(runner.fix_seen, [True])

    def test_log_file_written_per_step(self) -> None:
        """Captured output lands in the per-step log file."""
        with tempfile.TemporaryDirectory() as directory:
            log_dir = Path(directory)
            reporter = zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO())
            results, _code = zxcp_ci.run_steps(
                [make_step("a:b")],
                FakeRunner({"a:b": 1}, outputs={"a:b": "compiler says no"}),
                reporter,
                log_dir=log_dir,
            )
            log = log_dir / "a-b.log"
            self.assertTrue(log.is_file())
            self.assertIn("compiler says no", log.read_text(encoding="utf-8"))
            self.assertEqual(results[0].log, log)


class ReporterTests(unittest.TestCase):
    """Check reporter rendering with in-memory streams."""

    def test_pretty_grouped_lines_and_verdict(self) -> None:
        """Pretty prints scope heading, symbol line, and verdict."""
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.PrettyReporter(out=out, err=err, color=False)
        step = make_step("rust:clippy")
        reporter.step_start(step, 3, 9)
        result = StepResult(step=step, status="pass", exit_code=0, seconds=1.5)
        reporter.step_end(result)
        reporter.summary([result], 1.5)
        text = out.getvalue()
        self.assertNotIn("[3/9]", text)
        self.assertIn("\nRust\n", "\n" + text)
        self.assertIn("✓ clippy", text)
        self.assertIn("1 passed in 1.5s · slowest: rust:clippy (100%)", text)

    def test_json_events_carry_raw_exit_and_clamped_summary(self) -> None:
        """JSON lines show raw child exit; summary shows clamped code."""
        out, err = FakeStream(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        step = make_step("rust:test", rerun="uv run scripts/check.py --only rust:test")
        reporter.step_start(step, 1, 1)
        result = StepResult(step=step, status="fail", exit_code=101, seconds=2.0, output="boom")
        reporter.step_end(result)
        reporter.summary([result], 2.0)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(events[0]["event"], "start")
        self.assertEqual(events[1]["event"], "end")
        self.assertEqual(events[1]["exit"], 101)
        self.assertEqual(events[1]["rerun"], "uv run scripts/check.py --only rust:test")
        self.assertEqual(events[2]["event"], "summary")
        self.assertEqual(events[2]["exit"], 1)
        self.assertIn("FAIL", err.getvalue())

    def test_github_groups_summary_file(self) -> None:
        """Github reporter groups steps and appends the step summary."""
        out, err = io.StringIO(), io.StringIO()
        with tempfile.TemporaryDirectory() as directory:
            summary_path = Path(directory) / "summary.md"
            reporter = zxcp_ci.GithubReporter(out=out, err=err, step_summary_path=summary_path)
            step = make_step("rust:fmt")
            reporter.step_start(step, 1, 4)
            result = StepResult(step=step, status="fail", exit_code=1, seconds=0.5)
            reporter.step_end(result)
            reporter.summary([result], 0.5)
            written = Path(summary_path).read_text(encoding="utf-8")
        text = out.getvalue()
        self.assertIn("::group::rust:fmt [1/4]", text)
        self.assertIn("::error::rust:fmt failed (exit 1", text)
        self.assertIn("::endgroup::", text)
        self.assertIn("rust:fmt", written)

    def test_plain_failure_shows_tail_hint_log_rerun(self) -> None:
        """Plain failure detail includes hint, tail, log, and rerun."""
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.PlainReporter(out=out, err=err)
        step = make_step("rust:fmt", hint="fix it", rerun="rerun me")
        result = StepResult(
            step=step,
            status="fail",
            exit_code=1,
            seconds=0.1,
            output="line1\nline2",
            log=Path("target/zxcp-check/rust-fmt.log"),
        )
        reporter.step_end(result)
        text = err.getvalue()
        self.assertIn("hint: fix it", text)
        self.assertIn("line2", text)
        self.assertIn("full log:", text)
        self.assertIn("rerun me", text)


class HelperTests(unittest.TestCase):
    """Check exit clamping, color gates, format resolution, preflight."""

    def test_clamp_exit_code(self) -> None:
        """Clamp maps pass to 0 and every failure to 1."""
        self.assertEqual(zxcp_ci.clamp_exit_code(0), 0)
        self.assertEqual(zxcp_ci.clamp_exit_code(7), 1)
        self.assertEqual(zxcp_ci.clamp_exit_code(-9), 1)

    def test_color_gating(self) -> None:
        """Color needs a TTY; NO_COLOR blocks; FORCE_COLOR wins."""
        self.assertTrue(zxcp_ci.color_enabled({}, FakeStream(tty=True)))
        self.assertFalse(zxcp_ci.color_enabled({}, FakeStream(tty=False)))
        self.assertFalse(zxcp_ci.color_enabled({"NO_COLOR": "1"}, FakeStream(tty=True)))
        self.assertTrue(zxcp_ci.color_enabled({"FORCE_COLOR": "1"}, FakeStream(tty=False)))
        self.assertTrue(
            zxcp_ci.color_enabled({"FORCE_COLOR": "1", "NO_COLOR": "1"}, FakeStream(tty=False))
        )

    def test_resolve_format(self) -> None:
        """Format resolution: explicit, then CI, then TTY, else plain."""
        self.assertEqual(zxcp_ci.resolve_format("json", {}, FakeStream(tty=True)), "json")
        self.assertEqual(
            zxcp_ci.resolve_format(None, {"GITHUB_ACTIONS": "true"}, FakeStream()),
            "github",
        )
        self.assertEqual(zxcp_ci.resolve_format(None, {}, FakeStream(tty=True)), "pretty")
        self.assertEqual(zxcp_ci.resolve_format(None, {}, FakeStream()), "plain")

    def test_preflight_names_skip_combination(self) -> None:
        """Missing cargo names the --only combo that avoids it."""
        steps = [make_step("rust:fmt"), make_step("python:ruff-check")]
        missing = zxcp_ci.preflight(steps, which=lambda _name: None)
        by_name = {tool.name: tool for tool in missing}
        self.assertIn("cargo", by_name)
        self.assertIn("--only python", by_name["cargo"].hint)
        self.assertIn("uv", by_name)

    def test_gradle_wrapper_windows_injection(self) -> None:
        """Windows wrapper command uses COMSPEC and the batch name."""
        command = zxcp_ci.gradle_wrapper_command(Path("p"), "build", windows=True)
        self.assertEqual(command[1:], ["/c", "gradlew.bat", "build"])
        command = zxcp_ci.gradle_wrapper_command(Path("p"), "build", windows=False)
        self.assertEqual(command, [str(Path("p") / "gradlew"), "build"])

    def test_make_reporter_unknown_format(self) -> None:
        """Unknown formats are rejected."""
        with self.assertRaises(ValueError):
            zxcp_ci.make_reporter("bogus", stdout=io.StringIO(), environ={})


class DiagnosticsTests(unittest.TestCase):
    """Check generic failure diagnostics parsing."""

    def test_ruff_and_clippy_locations(self) -> None:
        """Ruff coded lines and Clippy arrows both parse."""
        output = (
            "src/main.py:10:5: E501 line too long\n"
            "warning: something\n"
            " --> crates/x.rs:3:9\n"
            "  |         ^\n"
        )
        diagnostics, truncated = zxcp_ci.parse_diagnostics(output)
        self.assertEqual(truncated, 0)
        self.assertEqual(len(diagnostics), 2)
        self.assertEqual(diagnostics[0]["path"], "src/main.py")
        self.assertEqual(diagnostics[0]["code"], "E501")
        self.assertEqual(diagnostics[0]["message"], "line too long")
        self.assertEqual(diagnostics[1]["path"], "crates/x.rs")
        self.assertEqual(diagnostics[1]["line"], 3)

    def test_clippy_blank_line_run_parses_promptly(self) -> None:
        """A long blank-line run after a Clippy location parses promptly."""

        output = " --> crates/x.rs:3:9\n" + "\n" * 100_000
        started = time.monotonic()
        diagnostics, truncated = zxcp_ci.parse_diagnostics(output)
        elapsed = time.monotonic() - started
        self.assertLess(elapsed, 5.0)
        self.assertEqual(truncated, 0)
        self.assertEqual(len(diagnostics), 1)
        self.assertEqual(diagnostics[0]["path"], "crates/x.rs")
        self.assertEqual(diagnostics[0]["line"], 3)
        self.assertEqual(diagnostics[0]["col"], 9)

    def test_dedupe_and_cap(self) -> None:
        """Duplicates collapse and truncation is counted."""
        line = "src/a.py:1:1: E1 first\n"
        output = line * 3 + "".join(f"src/a.py:{n}:1: E1 msg{n}\n" for n in range(2, 30))
        diagnostics, truncated = zxcp_ci.parse_diagnostics(output, cap=5)
        self.assertEqual(len(diagnostics), 5)
        self.assertEqual(truncated, 24)

    def test_run_steps_attaches_diagnostics(self) -> None:
        """A failing step result carries parsed diagnostics."""
        reporter = zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO())
        results, _code = zxcp_ci.run_steps(
            [make_step("a:check")],
            FakeRunner({"a:check": 1}, outputs={"a:check": "src/a.py:2:3: E9 broken\n"}),
            reporter,
        )
        self.assertEqual(len(results[0].diagnostics), 1)
        self.assertEqual(results[0].diagnostics[0]["code"], "E9")


class ParallelTests(unittest.TestCase):
    """Check parallel lane scheduling and timeouts."""

    def test_before_edge_orders_jvm_before_rust(self) -> None:
        """With before=(jvm, rust), the rust lane waits for jvm."""
        steps = [
            make_step("rust:fmt"),
            make_step("jvm:gradle"),
            make_step("rust:test"),
        ]
        runner = FakeRunner(delays={"jvm:gradle": 0.05})
        reporter = zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO())
        results, code = zxcp_ci.run_steps(
            steps,
            runner,
            reporter,
            jobs=2,
            before=("jvm", "rust"),
        )
        started = [step.id for step in runner.steps]
        self.assertEqual(code, 0)
        self.assertEqual([r.step.id for r in results], ["rust:fmt", "jvm:gradle", "rust:test"])
        self.assertLess(started.index("jvm:gradle"), started.index("rust:fmt"))

    def test_subprocess_timeout_status(self) -> None:
        """A step exceeding its timeout reports timeout with the kill code."""

        step = Step(
            id="a:slow",
            cmd=(sys.executable, "-c", "import time; time.sleep(5)"),
            cwd=Path("."),
        )
        result = zxcp_ci.SubprocessRunner().run(step, timeout=0.2)
        self.assertEqual(result.status, "timeout")
        if not zxcp_ci.is_windows():
            self.assertEqual(result.exit_code, -9)

    def test_interrupt_during_lane_submission_kills_active_lane(self) -> None:
        """Ctrl-C while submitting cancels the lane already running."""
        steps = [make_step("a:x"), make_step("b:y")]
        runner = BlockingRunner()
        filled: list[zxcp_ci.StepResult | None] = [None, None]
        captured: list[BaseException] = []
        real_submit = zxcp_ci.ThreadPoolExecutor.submit
        submissions = 0

        def submit(pool: object, fn: object, /, *args: object, **kwargs: object) -> object:
            """Submit the first lane, then interrupt the second submission."""
            nonlocal submissions
            submissions += 1
            if submissions > 1:
                raise KeyboardInterrupt
            future = real_submit(pool, fn, *args, **kwargs)  # type: ignore[arg-type]  # untyped pool submit
            if not runner.started.wait(timeout=5):
                raise AssertionError("first lane never started")
            return future

        def invoke() -> None:
            """Run the parallel lanes, capturing whatever escapes."""
            try:
                zxcp_ci._run_steps_parallel(
                    steps,
                    runner,
                    keep_going=True,
                    timeout=None,
                    log_dir=None,
                    fix=False,
                    jobs=2,
                    before=None,
                    cancelled=threading.Event(),
                    filled=filled,
                )
            except BaseException as error:  # noqa: BLE001 - asserted below
                captured.append(error)

        worker = threading.Thread(target=invoke, daemon=True)
        with mock.patch.object(zxcp_ci.ThreadPoolExecutor, "submit", submit):
            worker.start()
            try:
                worker.join(timeout=10)
                self.assertFalse(worker.is_alive())
                self.assertEqual(len(captured), 1)
                self.assertIsInstance(captured[0], KeyboardInterrupt)
                self.assertTrue(runner.killed)
            finally:
                runner.release.set()
                worker.join(timeout=5)


class RunnerRobustnessTests(unittest.TestCase):
    """Check the real subprocess runner against hostile children."""

    def test_non_utf8_output_does_not_crash(self) -> None:
        """Non-UTF-8 child output is captured and logged without crashing."""

        step = Step(
            id="a:bytes",
            cmd=(
                sys.executable,
                "-c",
                "import sys; sys.stdout.buffer.write(b'\\xff\\xfe caf\\xe9\\n'); sys.exit(1)",
            ),
            cwd=Path("."),
        )
        with tempfile.TemporaryDirectory() as directory:
            reporter = zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO())
            results, code = zxcp_ci.run_steps(
                [step],
                zxcp_ci.SubprocessRunner(),
                reporter,
                log_dir=Path(directory),
            )
            log = Path(directory) / "a-bytes.log"
            self.assertTrue(log.is_file())
        self.assertEqual(code, 1)
        self.assertEqual(results[0].status, "fail")
        self.assertEqual(results[0].exit_code, 1)

    def test_timeout_returns_promptly_with_setsid_grandchild(self) -> None:
        """A setsid grandchild holding the pipe cannot hang the timeout."""

        step = Step(
            id="a:daemon",
            cmd=(
                sys.executable,
                "-c",
                (
                    "import subprocess,sys,time;"
                    "subprocess.Popen([sys.executable,'-c','import time; time.sleep(30)'],"
                    "start_new_session=True);"
                    "time.sleep(30)"
                ),
            ),
            cwd=Path("."),
        )
        started = time.monotonic()
        result = zxcp_ci.SubprocessRunner().run(step, timeout=0.3)
        elapsed = time.monotonic() - started
        self.assertEqual(result.status, "timeout")
        self.assertLess(elapsed, 3.0)

    def test_timeout_output_kept_when_grandchild_holds_pipe(self) -> None:
        """Bytes printed before a timeout survive into the result and log."""

        step = Step(
            id="a:daemon",
            cmd=(
                sys.executable,
                "-c",
                (
                    "import subprocess,sys,time;"
                    "sys.stdout.buffer.write(b'out-marker \\xff\\n');"
                    "sys.stdout.buffer.flush();"
                    "print('err-marker',file=sys.stderr,flush=True);"
                    "subprocess.Popen([sys.executable,'-c','import time; time.sleep(30)'],"
                    "start_new_session=True);"
                    "time.sleep(30)"
                ),
            ),
            cwd=Path("."),
        )
        with tempfile.TemporaryDirectory() as directory:
            reporter = zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO())
            results, _code = zxcp_ci.run_steps(
                [step],
                zxcp_ci.SubprocessRunner(),
                reporter,
                timeout=0.3,
                log_dir=Path(directory),
            )
            log_path = Path(directory) / "a-daemon.log"
            self.assertTrue(log_path.is_file())
            log_bytes = log_path.read_bytes()
        self.assertEqual(results[0].status, "timeout")
        self.assertIn("out-marker", results[0].output)
        self.assertIn("err-marker", results[0].output)
        self.assertIn(b"\xff", results[0].output.encode("utf-8", "surrogateescape"))
        self.assertIn(b"out-marker", log_bytes)
        self.assertIn(b"err-marker", log_bytes)
        self.assertIn(b"\xff", log_bytes)

    def test_timeout_snapshots_decode_bytes_and_keep_str(self) -> None:
        """Byte-valued timeout snapshots decode; str and None are unchanged."""

        scenarios = [
            (
                "partial fallback",
                (b"partial-out \xff\n", b"partial-err\n"),
                (b"", None),
                "partial-out \udcff\npartial-err\n",
            ),
            (
                "second snapshot",
                (None, None),
                (b"second-out\n", "second-err\n"),
                "second-out\nsecond-err\n",
            ),
            (
                "str partial",
                ("str-out\n", None),
                (None, None),
                "str-out\n",
            ),
        ]
        for name, first, second, expected in scenarios:
            with self.subTest(name=name):

                def on_communicate(
                    call_number: int,
                    first: tuple[object, object] = first,
                    second: tuple[object, object] = second,
                ) -> tuple[str, None]:
                    if call_number == 1:
                        time.sleep(0.06)
                        raise subprocess.TimeoutExpired(
                            ("true",), 0.05, output=first[0], stderr=first[1]
                        )
                    if call_number == 2:
                        raise subprocess.TimeoutExpired(
                            ("true",), 2, output=second[0], stderr=second[1]
                        )
                    raise AssertionError("fake child communicate called unboundedly")

                fake = FakeChildProcess(on_communicate=on_communicate)

                def record_kill(process: FakeChildProcess) -> None:
                    process.returncode = -9

                with (
                    mock.patch.object(zxcp_ci.subprocess, "Popen", return_value=fake),
                    mock.patch.object(zxcp_ci, "_kill_group", record_kill),
                ):
                    result = zxcp_ci.SubprocessRunner().run(make_step(), timeout=0.05)
                self.assertEqual(result.status, "timeout")
                self.assertEqual(result.output, expected)

    def test_timeout_exit_code_is_signal_death(self) -> None:
        """Timeout results carry the killed child's real returncode."""

        if zxcp_ci.is_windows():
            self.skipTest("POSIX signal returncodes only")
        step = Step(
            id="a:slow",
            cmd=(sys.executable, "-c", "import time; time.sleep(5)"),
            cwd=Path("."),
        )
        result = zxcp_ci.SubprocessRunner().run(step, timeout=0.2)
        self.assertEqual(result.status, "timeout")
        self.assertEqual(result.exit_code, -9)

    def test_empty_command_is_env_not_crash(self) -> None:
        """An empty command reports env instead of raising IndexError."""
        step = Step(id="a:empty", cmd=(), cwd=Path("."))
        result = zxcp_ci.SubprocessRunner().run(step)
        self.assertEqual(result.status, "env")

    def test_invalid_timeout_is_env_not_crash(self) -> None:
        """NaN/inf timeouts report env instead of raising ValueError."""

        step = Step(
            id="a:ok",
            cmd=(sys.executable, "-c", "pass"),
            cwd=Path("."),
        )
        result = zxcp_ci.SubprocessRunner().run(step, timeout=float("nan"))
        self.assertEqual(result.status, "env")

    def test_output_is_capped(self) -> None:
        """Captured output retains only a bounded tail."""

        step = Step(
            id="a:chatty",
            cmd=(sys.executable, "-c", "print('x' * 2000000)"),
            cwd=Path("."),
        )
        result = zxcp_ci.SubprocessRunner().run(step)
        self.assertEqual(result.status, "pass")
        self.assertLessEqual(len(result.output), 1_000_100)
        self.assertIn("truncated", result.output[:80])

    def test_verbose_echo_once_no_bare_dollar_line(self) -> None:
        """Verbose echo is one indented line on stderr, never bare ``$ ``."""

        step = Step(id="a:echo", cmd=(sys.executable, "-c", "pass"), cwd=Path("."))
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            result = zxcp_ci.SubprocessRunner(verbose=True).run(step)
        self.assertEqual(result.status, "pass")
        echo_lines = [line for line in err.getvalue().splitlines() if "$" in line]
        self.assertEqual(len(echo_lines), 1)
        self.assertTrue(echo_lines[0].startswith("  $ "))
        self.assertFalse(err.getvalue().startswith("$ "))

    def test_verbose_returns_captured_stdout_and_stderr(self) -> None:
        """Verbose mode streams to each stream and returns captured output."""

        step = Step(
            id="a:probe",
            cmd=(
                sys.executable,
                "-c",
                (
                    "import sys; print('to-stdout'); "
                    "print('openjdk version \"21.0.5\"', file=sys.stderr)"
                ),
            ),
            cwd=Path("."),
        )
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            result = zxcp_ci.SubprocessRunner(verbose=True).run(step)
        self.assertEqual(result.status, "pass")
        self.assertIn("to-stdout", result.output)
        self.assertIn('openjdk version "21.0.5"', result.output)
        self.assertEqual(out.getvalue(), "to-stdout\n")
        self.assertIn('openjdk version "21.0.5"', err.getvalue())

    def test_non_verbose_captures_without_streaming(self) -> None:
        """Non-verbose mode captures output without streaming it live."""

        step = Step(
            id="a:probe",
            cmd=(
                sys.executable,
                "-c",
                (
                    "import sys; print('to-stdout'); "
                    "print('openjdk version \"21.0.5\"', file=sys.stderr)"
                ),
            ),
            cwd=Path("."),
        )
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            result = zxcp_ci.SubprocessRunner().run(step)
        self.assertEqual(result.status, "pass")
        self.assertIn("to-stdout", result.output)
        self.assertIn('openjdk version "21.0.5"', result.output)
        self.assertEqual(out.getvalue(), "")
        self.assertEqual(err.getvalue(), "")

    def test_log_write_failure_degrades(self) -> None:
        """A log_dir that is a file warns instead of crashing the run."""
        with tempfile.TemporaryDirectory() as directory:
            blocker = Path(directory) / "blocker"
            blocker.write_text("x", encoding="utf-8")
            reporter = zxcp_ci.PlainReporter(out=io.StringIO(), err=io.StringIO())
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                results, code = zxcp_ci.run_steps(
                    [make_step("a:b")],
                    FakeRunner({"a:b": 0}, outputs={"a:b": "output to log"}),
                    reporter,
                    log_dir=blocker,
                )
        self.assertEqual(code, 0)
        self.assertEqual(results[0].status, "pass")
        self.assertIsNone(results[0].log)
        self.assertIn("warning: cannot write log for a:b", stderr.getvalue())


class TeeStreamTests(unittest.TestCase):
    """Check verbose teeing stops when the step has finished."""

    def test_tee_stops_writing_after_bounded_join_expires(self) -> None:
        """Late chunks after join expiry are neither shown nor captured."""
        stream = BlockedStream()
        dest = io.StringIO()
        captured: list[str] = []
        lock = threading.Lock()
        stop = threading.Event()
        thread = threading.Thread(
            target=zxcp_ci._tee_stream,
            args=(stream, dest, captured, lock, stop),
            daemon=True,
        )
        thread.start()
        try:
            stream.push(b"first")
            self.assertTrue(stream.second_read.wait(timeout=5))
            zxcp_ci._join_tee_threads([thread], grace=0.05, stop=stop)
            self.assertTrue(stop.is_set())
            self.assertTrue(thread.is_alive())
            stream.push(b"late")
            thread.join(timeout=5)
            self.assertFalse(thread.is_alive())
            self.assertEqual(dest.getvalue(), "first")
            self.assertEqual("".join(captured), "first")
        finally:
            stop.set()
            stream.close()
            thread.join(timeout=5)

    def test_chunk_waiting_on_capture_lock_at_stop_is_discarded(self) -> None:
        """A chunk decoded before stop but held on the lock is dropped whole."""
        stream = BlockedStream()
        dest = io.StringIO()
        captured: list[str] = []
        real_lock = threading.Lock()
        lock = SignallingLock(real_lock)
        stop = threading.Event()
        thread = threading.Thread(
            target=zxcp_ci._tee_stream,
            args=(stream, dest, captured, lock, stop),
            daemon=True,
        )
        real_lock.acquire()
        held = True
        thread.start()
        try:
            stream.push(b"held")
            self.assertTrue(lock.attempted.wait(timeout=5))
            stop.set()
            real_lock.release()
            held = False
            stream.close()
            thread.join(timeout=5)
            self.assertFalse(thread.is_alive())
            self.assertEqual(dest.getvalue(), "")
            self.assertEqual(captured, [])
        finally:
            stop.set()
            if held:
                real_lock.release()
            stream.close()
            thread.join(timeout=5)


class RegistrationCancellationTests(unittest.TestCase):
    """Check registration and cancellation agree on exactly one kill."""

    def test_registration_after_snapshot_is_killed_once(self) -> None:
        """A child registered after the snapshot is still killed once."""
        runner = zxcp_ci.SubprocessRunner()
        cancelled = threading.Event()
        previous = zxcp_ci.install_sigint_handler(runner, cancelled)
        fake = FakeChildProcess()
        kills: list[FakeChildProcess] = []

        def record_kill(process: FakeChildProcess) -> None:
            kills.append(process)
            process.returncode = -9

        try:
            cancelled.set()
            runner.kill_active()
            with (
                mock.patch.object(zxcp_ci.subprocess, "Popen", return_value=fake),
                mock.patch.object(zxcp_ci, "_kill_group", record_kill),
            ):
                runner.run(make_step())
                runner.kill_active()
        finally:
            zxcp_ci.restore_sigint_handler(previous)
        self.assertEqual(kills, [fake])
        self.assertEqual(runner._active, set())

    def test_interrupt_after_spawn_before_registration_kills_child(self) -> None:
        """An interrupt after Popen returns but before registration kills the child."""
        runner = zxcp_ci.SubprocessRunner(verbose=True)
        fake = FakeChildProcess()
        fake.stdout = object()  # type: ignore[attr-defined]
        fake.stderr = None  # type: ignore[attr-defined]
        kills: list[FakeChildProcess] = []

        def record_kill(process: FakeChildProcess) -> None:
            kills.append(process)
            process.returncode = -9

        class RaisingThread:
            """Thread stand-in whose start raises KeyboardInterrupt."""

            def __init__(self, *args: object, **kwargs: object) -> None:
                """Accept and ignore the real thread arguments."""

            def start(self) -> None:
                """Raise KeyboardInterrupt instead of starting."""
                raise KeyboardInterrupt

        with (
            mock.patch.object(zxcp_ci.subprocess, "Popen", return_value=fake),
            mock.patch.object(zxcp_ci, "_kill_group", record_kill),
            mock.patch.object(zxcp_ci.threading, "Thread", RaisingThread),
            self.assertRaises(KeyboardInterrupt),
        ):
            runner.run(make_step())
        self.assertEqual(kills, [fake])
        self.assertEqual(runner._active, set())
        self.assertEqual(runner._kill_claimed, set())

    def test_snapshot_race_with_local_cleanup_kills_once(self) -> None:
        """Snapshot and local cleanup paths claim the child once together."""
        runner = zxcp_ci.SubprocessRunner()
        communicate_entered = threading.Event()
        release_communicate = threading.Event()
        kills: list[FakeChildProcess] = []

        def record_kill(process: FakeChildProcess) -> None:
            kills.append(process)
            process.returncode = -9

        def on_communicate(call_number: int) -> tuple[str, None]:
            if call_number == 1:
                communicate_entered.set()
                if not release_communicate.wait(timeout=5):
                    raise AssertionError("communicate latch was never released")
                raise KeyboardInterrupt
            raise AssertionError("fake child communicate called unboundedly")

        fake = FakeChildProcess(on_communicate=on_communicate)
        outcome: dict[str, object] = {}

        def target() -> None:
            try:
                outcome["result"] = runner.run(make_step())
            except KeyboardInterrupt:
                outcome["interrupted"] = True

        worker = threading.Thread(target=target)
        with (
            mock.patch.object(zxcp_ci.subprocess, "Popen", return_value=fake),
            mock.patch.object(zxcp_ci, "_kill_group", record_kill),
        ):
            worker.start()
            try:
                self.assertTrue(communicate_entered.wait(timeout=5))
                runner.kill_active()
            finally:
                release_communicate.set()
                worker.join(timeout=5)
                runner.kill_active()
        self.assertFalse(worker.is_alive())
        self.assertEqual(kills, [fake])
        self.assertEqual(outcome.get("interrupted"), True)

    def test_normal_run_without_cancellation_is_unchanged(self) -> None:
        """No cancellation: the child runs, passes, and is never killed."""
        runner = zxcp_ci.SubprocessRunner()
        fake = FakeChildProcess(output="hello\n")
        kills: list[FakeChildProcess] = []
        with (
            mock.patch.object(zxcp_ci.subprocess, "Popen", return_value=fake),
            mock.patch.object(zxcp_ci, "_kill_group", kills.append),
        ):
            result = runner.run(make_step())
        self.assertEqual(result.status, "pass")
        self.assertEqual(result.exit_code, 0)
        self.assertEqual(result.output, "hello\n")
        self.assertEqual(kills, [])
        self.assertEqual(runner._active, set())


class WindowsTimeoutCleanupTests(unittest.TestCase):
    """Check Windows timeout cleanup kills the tree without blocking."""

    def test_windows_timeout_kills_process_tree_once(self) -> None:
        """A Windows timeout issues one tree kill for the root pid."""
        runner = zxcp_ci.SubprocessRunner()

        def on_communicate(call_number: int) -> tuple[str, None]:
            if call_number == 1:
                raise subprocess.TimeoutExpired("cmd", 0, output="partial")
            return ("partial-after-kill", None)

        fake = FakeChildProcess(on_communicate=on_communicate)
        taskkill_calls: list[list[str]] = []

        def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            taskkill_calls.append(list(command))
            return subprocess.CompletedProcess(args=command, returncode=0)

        with (
            mock.patch.object(zxcp_ci, "is_windows", return_value=True),
            mock.patch.object(zxcp_ci.subprocess, "Popen", return_value=fake),
            mock.patch.object(zxcp_ci.subprocess, "run", side_effect=fake_run),
        ):
            result = runner.run(make_step(), timeout=0)
        self.assertEqual(result.status, "timeout")
        self.assertEqual(result.output, "partial-after-kill")
        self.assertEqual(
            taskkill_calls,
            [["taskkill", "/PID", str(fake.pid), "/T", "/F"]],
        )

    def test_windows_cleanup_never_blocks_on_stdout_close(self) -> None:
        """A blocking stdout close cannot hang Windows timeout cleanup."""
        close_started = threading.Event()
        release_close = threading.Event()

        class BlockingStdout:
            """Stdout stand-in whose close blocks until released."""

            def close(self) -> None:
                """Block until the test releases the close."""
                close_started.set()
                release_close.wait()

        def on_communicate(call_number: int) -> tuple[str, None]:
            raise subprocess.TimeoutExpired("cmd", 2, output="")

        fake = FakeChildProcess(on_communicate=on_communicate)
        fake.stdout = BlockingStdout()
        outcome: dict[str, object] = {}

        def collect() -> None:
            outcome["output"] = zxcp_ci._collect_after_kill(fake, "partial", verbose=False)

        worker = threading.Thread(target=collect, daemon=True)
        with mock.patch.object(zxcp_ci, "is_windows", return_value=True):
            worker.start()
            worker.join(timeout=3)
            blocked = worker.is_alive()
            release_close.set()
            worker.join(timeout=5)
        self.assertFalse(blocked, "Windows cleanup blocked on stdout close")
        self.assertFalse(worker.is_alive())
        self.assertEqual(outcome.get("output"), "partial")
        self.assertFalse(close_started.is_set())

    def test_windows_taskkill_failure_falls_back_to_direct_kill(self) -> None:
        """When taskkill cannot run, the direct child is still killed."""

        def run_case(error: OSError | None, returncode: int) -> None:
            def fake_run(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
                if error is not None:
                    raise error
                return subprocess.CompletedProcess(args=command, returncode=returncode)

            fake = FakeChildProcess()
            with (
                mock.patch.object(zxcp_ci, "is_windows", return_value=True),
                mock.patch.object(zxcp_ci.subprocess, "run", side_effect=fake_run),
            ):
                zxcp_ci._kill_group(fake)
            self.assertEqual(fake.returncode, -9)

        run_case(OSError("missing"), 0)
        run_case(None, 1)


def _interrupt_driver(driver: subprocess.Popen[str]) -> None:
    """Deliver an interrupt to a driver process group.

    On Windows, ``GenerateConsoleCtrlEvent`` with ``CTRL_C_EVENT`` and a
    nonzero group id succeeds but is not received by that group, so the
    group-addressable ``CTRL_BREAK_EVENT`` targets the driver pid (its
    process group, via ``CREATE_NEW_PROCESS_GROUP``) instead.
    ``send_signal`` reaches ``GenerateConsoleCtrlEvent(event, pid)``
    through ``os.kill``. Test drivers translate the resulting
    ``SIGBREAK`` into the same ``KeyboardInterrupt`` a SIGINT handler
    raises. On POSIX, SIGINT is sent to the driver pid as before.

    Args:
        driver: Driver process to interrupt.

    Raises:
        OSError: When the Windows console event cannot be sent.
    """
    if zxcp_ci.is_windows():
        driver.send_signal(getattr(signal, "CTRL_BREAK_EVENT", 1))
    else:
        driver.send_signal(signal.SIGINT)


# Installed at the top of every SIGINT test driver: translate SIGBREAK to
# KeyboardInterrupt, recording cancellation without taking the runner lock.
# The handler reads the driver's ``cancelled`` event or its runner's
# bound cancellation event from globals at delivery time, so it may be
# installed before either exists. It is a no-op where SIGBREAK is absent.
_DRIVER_BREAK_SNIPPET = (
    "import signal as _break_signal\n"
    "_sigbreak = getattr(_break_signal, 'SIGBREAK', None)\n"
    "if _sigbreak is not None:\n"
    "    def _handle_break(signum, frame):\n"
    "        _cancelled = globals().get('cancelled')\n"
    "        if _cancelled is None:\n"
    "            _runner = globals().get('runner')\n"
    "            _cancelled = (\n"
    "                getattr(_runner, '_cancelled_event', None)\n"
    "                if _runner is not None\n"
    "                else None\n"
    "            )\n"
    "        if _cancelled is not None:\n"
    "            _cancelled.set()\n"
    "        raise KeyboardInterrupt\n"
    "    _break_signal.signal(_sigbreak, _handle_break)\n"
)

# Lane children inherit the driver process group on Windows
# (``start_new_session`` is POSIX-only there), so the targeted break
# would reach them too. Ignore SIGBREAK before publishing readiness:
# only the driver receives the interrupt and the runner kills the
# children, mirroring POSIX SIGINT-to-driver-pid delivery.
_CHILD_IGNORE_SIGBREAK = (
    "import signal as _child_signal\n"
    "_child_sigbreak = getattr(_child_signal, 'SIGBREAK', None)\n"
    "if _child_sigbreak is not None:\n"
    "    _child_signal.signal(_child_sigbreak, _child_signal.SIG_IGN)\n"
)

_SINGLE_CHILD_CODE = (
    _CHILD_IGNORE_SIGBREAK
    + "import sys, time\n"
    + 'open(sys.argv[2], "w").write("ready")\n'
    + "time.sleep(1.5)\n"
    + 'open(sys.argv[1], "w").write("x")\n'
)

_PARALLEL_CHILD_CODE = (
    _CHILD_IGNORE_SIGBREAK
    + "import sys, time\n"
    + 'open(sys.argv[1], "w").write("ready")\n'
    + "time.sleep(1.5)\n"
)


def _wait_for_files(
    paths: list[Path],
    timeout: float = 10,
    driver: subprocess.Popen[str] | None = None,
) -> bool:
    """Wait on a bounded latch until every path exists.

    Args:
        paths: Marker files that must all exist.
        timeout: Maximum seconds to wait.
        driver: Driver process; if it exits first, fail at once with
            its exit code instead of burning the full timeout.

    Returns:
        Whether every path existed before the deadline.

    Raises:
        AssertionError: When the driver exits before every path exists.
    """
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if all(path.exists() for path in paths):
            return True
        if driver is not None and (returncode := driver.poll()) is not None:
            raise AssertionError(f"driver exited {returncode} before markers appeared: {paths}")
        time.sleep(0.05)
    return all(path.exists() for path in paths)


def _interrupt_creationflags() -> int:
    """Return creation flags for a driver that must receive Ctrl-C.

    Returns:
        ``CREATE_NEW_PROCESS_GROUP`` on Windows, otherwise zero.
    """
    if zxcp_ci.is_windows():
        return getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
    return 0


class SigintTests(unittest.TestCase):
    """Check Ctrl-C kills the child, prints a summary, and exits 130."""

    def test_windows_driver_gets_ctrl_break_event_posix_gets_sigint(self) -> None:
        """Windows drivers get CTRL_BREAK_EVENT; POSIX drivers get SIGINT."""

        class FakeDriver:
            """Driver stand-in recording signal delivery."""

            pid = 4242

            def __init__(self) -> None:
                self.sent: list[int] = []

            def send_signal(self, sig: int) -> None:
                """Record the signal instead of delivering it."""
                self.sent.append(sig)

        windows_driver = FakeDriver()
        with mock.patch.object(zxcp_ci, "is_windows", return_value=True):
            _interrupt_driver(windows_driver)  # type: ignore[arg-type]
            self.assertEqual(
                _interrupt_creationflags(),
                getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0),
            )
        self.assertEqual(
            windows_driver.sent,
            [getattr(signal, "CTRL_BREAK_EVENT", 1)],
        )
        self.assertNotEqual(
            windows_driver.sent[0],
            getattr(signal, "CTRL_C_EVENT", 0),
        )
        posix_driver = FakeDriver()
        with mock.patch.object(zxcp_ci, "is_windows", return_value=False):
            _interrupt_driver(posix_driver)  # type: ignore[arg-type]
            self.assertEqual(_interrupt_creationflags(), 0)
        self.assertEqual(posix_driver.sent, [signal.SIGINT])

    def test_lane_children_ignore_sigbreak_before_ready_marker(self) -> None:
        """Child snippets ignore SIGBREAK before writing readiness (construction pin).

        This asserts snippet construction only; it runs on Linux and
        executes no Windows delivery.
        """
        for code, ready_argv in (
            (_SINGLE_CHILD_CODE, "sys.argv[2]"),
            (_PARALLEL_CHILD_CODE, "sys.argv[1]"),
        ):
            self.assertIn("getattr(_child_signal, 'SIGBREAK', None)", code)
            ignore_at = code.index("_child_signal.signal(_child_sigbreak, _child_signal.SIG_IGN)")
            self.assertLess(ignore_at, code.index(ready_argv))

    def test_sigint_kills_child_and_summarizes(self) -> None:
        """SIGINT to the driver kills its child and exits 130."""

        scripts_dir = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory() as directory:
            marker = Path(directory) / "child-finished.txt"
            ready = Path(directory) / "ready.txt"
            driver_code = (
                "import sys\n"
                f"sys.path.insert(0, {str(scripts_dir)!r})\n"
                "import zxcp_ci\n"
                "from pathlib import Path\n"
                + _DRIVER_BREAK_SNIPPET
                + "step = zxcp_ci.Step(id='a:slow', "
                f"cmd=(sys.executable, '-c', {_SINGLE_CHILD_CODE!r}, "
                f"{str(marker)!r}, {str(ready)!r}), "
                "cwd=Path('.'))\n"
                "runner = zxcp_ci.SubprocessRunner()\n"
                "results, code = zxcp_ci.run_steps([step], runner, "
                "zxcp_ci.PlainReporter())\n"
                "print('CODE', code, flush=True)\n"
                "sys.exit(code)\n"
            )
            driver = subprocess.Popen(
                [sys.executable, "-c", driver_code],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                creationflags=_interrupt_creationflags(),
            )
            try:
                deadline = time.monotonic() + 10
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(0.05)
                self.assertTrue(ready.exists())
                _interrupt_driver(driver)
                output, _ = driver.communicate(timeout=10)
            finally:
                if driver.poll() is None:
                    driver.kill()
            self.assertEqual(driver.returncode, 130)
            self.assertIn("CODE 130", output)
            self.assertIn("SUMMARY", output)
            time.sleep(2.0)
            self.assertFalse(marker.exists())

    def test_sigint_handler_never_blocks_on_child_lock(self) -> None:
        """SIGINT while the main thread holds the child lock still exits 130."""

        scripts_dir = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory() as directory:
            ready = Path(directory) / "ready.txt"
            driver_code = (
                "import sys, threading, time\n"
                f"sys.path.insert(0, {str(scripts_dir)!r})\n"
                "import zxcp_ci\n"
                "from pathlib import Path\n"
                + _DRIVER_BREAK_SNIPPET
                + "runner = zxcp_ci.SubprocessRunner()\n"
                "cancelled = threading.Event()\n"
                "previous = zxcp_ci.install_sigint_handler(runner, cancelled)\n"
                "try:\n"
                "    with runner._lock:\n"
                f"        Path({str(ready)!r}).write_text('ready')\n"
                "        while True:\n"
                "            time.sleep(0.05)\n"
                "except KeyboardInterrupt:\n"
                "    pass\n"
                "finally:\n"
                "    zxcp_ci.restore_sigint_handler(previous)\n"
                "print('CANCELLED', cancelled.is_set(), flush=True)\n"
                "sys.exit(130 if cancelled.is_set() else 0)\n"
            )
            driver = subprocess.Popen(
                [sys.executable, "-c", driver_code],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                creationflags=_interrupt_creationflags(),
            )
            try:
                deadline = time.monotonic() + 10
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(0.05)
                self.assertTrue(ready.exists())
                _interrupt_driver(driver)
                try:
                    output, _ = driver.communicate(timeout=5)
                except subprocess.TimeoutExpired:
                    driver.kill()
                    driver.wait(timeout=5)
                    self.fail("SIGINT handler blocked on the active-child lock")
            finally:
                if driver.poll() is None:
                    driver.kill()
            self.assertEqual(driver.returncode, 130)
            self.assertIn("CANCELLED True", output)

    def test_sigint_kills_parallel_children_and_summarizes(self) -> None:
        """SIGINT in parallel lanes kills their children and exits 130."""

        scripts_dir = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory() as directory:
            marker_a = Path(directory) / "a-finished.txt"
            marker_b = Path(directory) / "b-finished.txt"
            ready_a = Path(directory) / "a-ready.txt"
            ready_b = Path(directory) / "b-ready.txt"

            def slow_step(step_id: str, marker: Path, ready: Path) -> str:
                return (
                    "zxcp_ci.Step(id="
                    f"{step_id!r}, "
                    f"cmd=(sys.executable, '-c', {_SINGLE_CHILD_CODE!r}, "
                    f"{str(marker)!r}, {str(ready)!r}), "
                    "cwd=Path('.'))"
                )

            driver_code = (
                "import sys\n"
                f"sys.path.insert(0, {str(scripts_dir)!r})\n"
                "import zxcp_ci\n"
                "from pathlib import Path\n"
                + _DRIVER_BREAK_SNIPPET
                + f"steps = [{slow_step('a:slow', marker_a, ready_a)}, "
                f"{slow_step('b:slow', marker_b, ready_b)}]\n"
                "runner = zxcp_ci.SubprocessRunner()\n"
                "results, code = zxcp_ci.run_steps([step for step in steps], "
                "runner, zxcp_ci.PlainReporter(), jobs=2)\n"
                "print('CODE', code, flush=True)\n"
                "sys.exit(code)\n"
            )
            driver = subprocess.Popen(
                [sys.executable, "-c", driver_code],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                creationflags=_interrupt_creationflags(),
            )
            try:
                self.assertTrue(
                    _wait_for_files([ready_a, ready_b], driver=driver),
                    "both parallel lanes must publish readiness before SIGINT",
                )
                _interrupt_driver(driver)
                output, _ = driver.communicate(timeout=10)
            finally:
                if driver.poll() is None:
                    driver.kill()
            self.assertEqual(driver.returncode, 130)
            self.assertIn("CODE 130", output)
            self.assertIn("SUMMARY", output)
            time.sleep(2.0)
            self.assertFalse(marker_a.exists())
            self.assertFalse(marker_b.exists())

    def test_parallel_sigint_summary_exit_agrees_with_process(self) -> None:
        """SIGINT in parallel lanes records cancelled steps and summary exit 130."""

        scripts_dir = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory() as directory:
            ready_a = Path(directory) / "a-ready.txt"
            ready_b = Path(directory) / "b-ready.txt"

            def slow_step(step_id: str, ready: Path) -> str:
                return (
                    "zxcp_ci.Step(id="
                    f"{step_id!r}, "
                    f"cmd=(sys.executable, '-c', {_PARALLEL_CHILD_CODE!r}, {str(ready)!r}), "
                    "cwd=Path('.'))"
                )

            driver_code = (
                "import sys\n"
                f"sys.path.insert(0, {str(scripts_dir)!r})\n"
                "import zxcp_ci\n"
                "from pathlib import Path\n"
                + _DRIVER_BREAK_SNIPPET
                + f"steps = [{slow_step('a:slow', ready_a)}, {slow_step('b:slow', ready_b)}]\n"
                "runner = zxcp_ci.SubprocessRunner()\n"
                "results, code = zxcp_ci.run_steps(steps, runner, "
                "zxcp_ci.JsonReporter(), jobs=2)\n"
                "print('CODE', code, flush=True)\n"
                "sys.exit(code)\n"
            )
            driver = subprocess.Popen(
                [sys.executable, "-c", driver_code],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                creationflags=_interrupt_creationflags(),
            )
            try:
                self.assertTrue(
                    _wait_for_files([ready_a, ready_b], driver=driver),
                    "both parallel lanes must publish readiness before SIGINT",
                )
                _interrupt_driver(driver)
                try:
                    output, _ = driver.communicate(timeout=10)
                except subprocess.TimeoutExpired:
                    driver.kill()
                    driver.wait(timeout=5)
                    self.fail("parallel SIGINT run did not finish")
            finally:
                if driver.poll() is None:
                    driver.kill()
            events = []
            for line in output.splitlines():
                if line.startswith("{"):
                    events.append(json.loads(line))
            ends = {event["id"]: event for event in events if event.get("event") == "end"}
            summaries = [event for event in events if event.get("event") == "summary"]
            self.assertEqual(driver.returncode, 130)
            self.assertEqual(len(summaries), 1)
            self.assertEqual(summaries[0]["exit"], 130)
            self.assertEqual(sorted(ends), ["a:slow", "b:slow"])
            self.assertEqual(
                [ends[step_id]["status"] for step_id in ("a:slow", "b:slow")],
                ["cancelled", "cancelled"],
            )
            self.assertEqual(summaries[0]["counts"]["cancelled"], 2)


class DiagnosticsDisplayTests(unittest.TestCase):
    """Check diagnostics never hide the real error text."""

    def test_clippy_output_keeps_error_text(self) -> None:
        """Clippy-shaped output shows both the error line and location."""
        output = (
            "error: unused variable: `x`\n"
            " --> crates/x.rs:3:9\n"
            "  |         ^\n"
            "  = help: prefix with underscore\n"
        )
        diagnostics, _truncated = zxcp_ci.parse_diagnostics(output)
        self.assertEqual(len(diagnostics), 1)
        result = StepResult(
            step=make_step("rust:clippy"),
            status="fail",
            exit_code=101,
            seconds=0.1,
            output=output,
        )
        result = zxcp_ci._with_diagnostics(result)
        lines = zxcp_ci.failure_lines(result)
        text = "\n".join(lines)
        self.assertIn("unused variable", text)
        self.assertIn("crates/x.rs:3:9", text)

    def test_panic_location_parses(self) -> None:
        """Cargo panic locations parse as diagnostics."""
        output = "thread 'main' panicked at crates/x.rs:10:5:\nindex out of bounds\n"
        diagnostics, _truncated = zxcp_ci.parse_diagnostics(output)
        self.assertEqual(len(diagnostics), 1)
        self.assertEqual(diagnostics[0]["path"], "crates/x.rs")
        self.assertEqual(diagnostics[0]["line"], 10)

    def test_same_location_different_codes_kept(self) -> None:
        """Same location with different codes is not collapsed."""
        output = "src/a.py:1:1: E501 one\nsrc/a.py:1:1: F401 two\n"
        diagnostics, truncated = zxcp_ci.parse_diagnostics(output)
        self.assertEqual(truncated, 0)
        self.assertEqual(len(diagnostics), 2)


class FixedFilesTests(unittest.TestCase):
    """Check --fix reports only files this run changed, before summary."""

    def test_json_fixed_event_shape_and_order(self) -> None:
        """JsonReporter emits one fixed event before the summary."""

        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.JsonReporter(out=out, err=err)
        step = make_step("rust:fmt")
        reporter.step_start(step, 1, 1)
        result = StepResult(step=step, status="pass", exit_code=0, seconds=0.1)
        reporter.step_end(result)
        reporter.fixed_files(["crates/x.rs"])
        reporter.summary([result], 0.1)
        events = [json.loads(line) for line in out.getvalue().splitlines()]
        kinds = [e["event"] for e in events]
        self.assertEqual(kinds, ["start", "end", "fixed", "summary"])
        self.assertEqual(events[2]["files"], ["crates/x.rs"])


class PreflightSkipTests(unittest.TestCase):
    """Check preflight ignores skipped steps and hints by step id."""

    def test_skipped_step_needs_no_tool(self) -> None:
        """A skipped ruff step does not demand uv."""
        steps = [
            make_step("python:ruff-check", skip_reason="no python changes"),
            make_step("rust:fmt"),
        ]
        missing = zxcp_ci.preflight(steps, which=lambda _name: None)
        self.assertNotIn("uv", {tool.name for tool in missing})

    def test_hint_names_step_ids_for_mixed_scope(self) -> None:
        """Mixed-scope hints name the surviving step ids."""
        steps = [make_step("python:ruff-check"), make_step("python:unittest")]
        missing = zxcp_ci.preflight(
            steps, which=lambda name: None if name == "uv" else "/bin/tool"
        )
        uv = {tool.name: tool for tool in missing}["uv"]
        self.assertIn("--only python:unittest", uv.hint)

    def test_hint_names_step_ids_for_disjoint_scopes(self) -> None:
        """Disjoint scopes still name exact ids, not expandable scopes."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "gradlew").write_text("", encoding="utf-8")
            (root / "gradlew.bat").write_text("", encoding="utf-8")
            steps = [
                make_step("python:unittest"),
                Step(id="jvm:gradle", cmd=("true",), cwd=root),
            ]
            with mock.patch.dict(os.environ, {"JAVA_HOME": ""}):
                missing = zxcp_ci.preflight(
                    steps,
                    which=lambda name: None if name == "java" else "/bin/tool",
                )
        self.assertEqual([tool.name for tool in missing], ["java"])
        self.assertEqual(missing[0].hint, "run with --only python:unittest to skip it")

    def test_java_missing_hint_excludes_jvm_step(self) -> None:
        """Missing java hints at scopes that do not need the JVM step."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            zxcp_ci.gradle_wrapper_path(root).write_text("", encoding="utf-8")
            steps = [
                Step(id="jvm:gradle", cmd=("true",), cwd=root),
                make_step("rust:fmt"),
                make_step("python:unittest"),
            ]
            with mock.patch.dict(os.environ, {"JAVA_HOME": ""}):
                missing = zxcp_ci.preflight(
                    steps,
                    which=lambda name: None if name == "java" else "/bin/tool",
                )
        self.assertEqual([tool.name for tool in missing], ["java"])
        self.assertEqual(missing[0].step_ids, ("jvm:gradle",))
        self.assertEqual(missing[0].hint, "run with --only rust:fmt,python:unittest to skip it")

    def test_wrapper_missing_hint_excludes_jvm_step(self) -> None:
        """A missing wrapper hints at scopes without the JVM step."""
        with tempfile.TemporaryDirectory() as directory:
            steps = [
                Step(id="jvm:gradle", cmd=("true",), cwd=Path(directory)),
                make_step("rust:fmt"),
            ]
            missing = zxcp_ci.preflight(
                steps,
                which=lambda name: "/bin/tool" if name == "cargo" else None,
            )
        self.assertEqual(missing[0].step_ids, ("jvm:gradle",))
        self.assertEqual(missing[0].hint, "run with --only rust:fmt to skip it")


class JavaHomePreflightTests(unittest.TestCase):
    """Check JVM preflight resolves Java through JAVA_HOME like the wrapper."""

    def _jvm_step(self, directory: str) -> Step:
        """Build a jvm:gradle step whose wrapper exists in directory.

        Args:
            directory: Directory holding the fake wrapper file.

        Returns:
            A jvm:gradle step rooted at directory.
        """
        root = Path(directory)
        zxcp_ci.gradle_wrapper_path(root).write_text("", encoding="utf-8")
        return Step(id="jvm:gradle", cmd=("true",), cwd=root)

    def _java_home(self, directory: str, executable: bool = True) -> Path:
        """Create a fake JAVA_HOME tree with a bin/java file.

        Args:
            directory: Directory to build the fake JDK under.
            executable: Whether to mark bin/java executable (POSIX).

        Returns:
            The fake JAVA_HOME directory.
        """
        home = Path(directory) / "jdk"
        java = home / "bin" / ("java.exe" if zxcp_ci.is_windows() else "java")
        java.parent.mkdir(parents=True)
        java.write_text("", encoding="utf-8")
        if executable and not zxcp_ci.is_windows():
            java.chmod(0o755)
        return home

    def test_java_home_without_path_java_passes_preflight(self) -> None:
        """A valid JAVA_HOME satisfies preflight with no java on PATH."""
        with tempfile.TemporaryDirectory() as directory:
            step = self._jvm_step(directory)
            home = self._java_home(directory)
            with mock.patch.dict(os.environ, {"JAVA_HOME": str(home)}):
                missing = zxcp_ci.preflight([step], which=lambda _name: None)
        self.assertEqual(missing, [])

    def test_no_java_anywhere_fails_preflight(self) -> None:
        """No JAVA_HOME and no PATH java still reports java missing."""
        with tempfile.TemporaryDirectory() as directory:
            step = self._jvm_step(directory)
            with mock.patch.dict(os.environ, {"JAVA_HOME": ""}):
                missing = zxcp_ci.preflight([step], which=lambda _name: None)
        self.assertEqual([tool.name for tool in missing], ["java"])
        self.assertEqual(missing[0].step_ids, ("jvm:gradle",))

    def test_invalid_java_home_does_not_fall_back_to_path(self) -> None:
        """A set JAVA_HOME without bin/java is missing, even with PATH java."""
        with tempfile.TemporaryDirectory() as directory:
            step = self._jvm_step(directory)
            home = Path(directory) / "missing-jdk"
            home.mkdir()
            with mock.patch.dict(os.environ, {"JAVA_HOME": str(home)}):
                missing = zxcp_ci.preflight([step], which=lambda _name: "/bin/java")
        self.assertEqual([tool.name for tool in missing], ["java"])

    def _both_wrappers_and_executables(self, directory: str) -> tuple[Step, Path]:
        """Build a step and JDK usable under either mocked platform.

        Args:
            directory: Directory holding the fake wrapper and JDK.

        Returns:
            A jvm:gradle step and its fake JAVA_HOME directory.
        """
        step = self._jvm_step(directory)
        Path(directory, "gradlew").write_text("", encoding="utf-8")
        Path(directory, "gradlew.bat").write_text("", encoding="utf-8")
        home = self._java_home(directory)
        for name in ("java", "java.exe"):
            exe = home / "bin" / name
            exe.write_text("", encoding="utf-8")
            if name == "java" and not zxcp_ci.is_windows():
                exe.chmod(0o755)
        return step, home

    def test_windows_quoted_java_home_passes_preflight(self) -> None:
        """A quoted JAVA_HOME passes on Windows, as gradlew.bat reads it."""
        with tempfile.TemporaryDirectory() as directory:
            step, home = self._both_wrappers_and_executables(directory)
            with (
                mock.patch.object(zxcp_ci, "is_windows", return_value=True),
                mock.patch.dict(os.environ, {"JAVA_HOME": f'"{home}"'}),
            ):
                missing = zxcp_ci.preflight([step], which=lambda _name: None)
        self.assertEqual(missing, [])

    def test_posix_quoted_java_home_is_literal(self) -> None:
        """A quoted JAVA_HOME fails on POSIX; gradlew uses the literal value."""
        with tempfile.TemporaryDirectory() as directory:
            step, home = self._both_wrappers_and_executables(directory)
            with (
                mock.patch.object(zxcp_ci, "is_windows", return_value=False),
                mock.patch.dict(os.environ, {"JAVA_HOME": f'"{home}"'}),
            ):
                missing = zxcp_ci.preflight([step], which=lambda _name: "/bin/java")
        self.assertEqual([tool.name for tool in missing], ["java"])

    def test_posix_trailing_space_java_home_is_literal(self) -> None:
        """A trailing-space JAVA_HOME fails on POSIX, never stripped."""
        with tempfile.TemporaryDirectory() as directory:
            step, home = self._both_wrappers_and_executables(directory)
            with (
                mock.patch.object(zxcp_ci, "is_windows", return_value=False),
                mock.patch.dict(os.environ, {"JAVA_HOME": f"{home} "}),
            ):
                missing = zxcp_ci.preflight([step], which=lambda _name: "/bin/java")
        self.assertEqual([tool.name for tool in missing], ["java"])

    def test_windows_unset_java_home_falls_back_to_path(self) -> None:
        """An unset JAVA_HOME falls back to PATH java on Windows."""
        with tempfile.TemporaryDirectory() as directory:
            step, _home = self._both_wrappers_and_executables(directory)
            with (
                mock.patch.object(zxcp_ci, "is_windows", return_value=True),
                mock.patch.dict(os.environ),
            ):
                os.environ.pop("JAVA_HOME", None)
                missing = zxcp_ci.preflight([step], which=lambda _name: "/bin/java")
        self.assertEqual(missing, [])

    def test_windows_empty_java_home_does_not_fall_back_to_path(self) -> None:
        """A set-but-empty JAVA_HOME is invalid on Windows, with no PATH fallback."""
        with tempfile.TemporaryDirectory() as directory:
            step, _home = self._both_wrappers_and_executables(directory)
            for value in ("", '""', '"'):
                with (
                    self.subTest(value=value),
                    mock.patch.object(zxcp_ci, "is_windows", return_value=True),
                    mock.patch.dict(os.environ, {"JAVA_HOME": value}),
                ):
                    missing = zxcp_ci.preflight([step], which=lambda _name: "/bin/java")
                self.assertEqual([tool.name for tool in missing], ["java"])

    def test_posix_unset_java_home_falls_back_to_path(self) -> None:
        """An unset JAVA_HOME falls back to PATH java on POSIX."""
        with tempfile.TemporaryDirectory() as directory:
            step, _home = self._both_wrappers_and_executables(directory)
            with (
                mock.patch.object(zxcp_ci, "is_windows", return_value=False),
                mock.patch.dict(os.environ),
            ):
                os.environ.pop("JAVA_HOME", None)
                missing = zxcp_ci.preflight([step], which=lambda _name: "/bin/java")
        self.assertEqual(missing, [])

    def test_posix_empty_java_home_falls_back_to_path(self) -> None:
        """An empty JAVA_HOME falls back to PATH java on POSIX, as gradlew does."""
        with tempfile.TemporaryDirectory() as directory:
            step, _home = self._both_wrappers_and_executables(directory)
            with (
                mock.patch.object(zxcp_ci, "is_windows", return_value=False),
                mock.patch.dict(os.environ, {"JAVA_HOME": ""}),
            ):
                missing = zxcp_ci.preflight([step], which=lambda _name: "/bin/java")
        self.assertEqual(missing, [])

    @unittest.skipIf(zxcp_ci.is_windows(), "POSIX executable bit fixture")
    def test_non_executable_java_home_does_not_fall_back_to_path(self) -> None:
        """A non-executable JAVA_HOME java is missing, even with PATH java."""
        with tempfile.TemporaryDirectory() as directory:
            step = self._jvm_step(directory)
            home = self._java_home(directory, executable=False)
            with mock.patch.dict(os.environ, {"JAVA_HOME": str(home)}):
                missing = zxcp_ci.preflight([step], which=lambda _name: "/bin/java")
        self.assertEqual([tool.name for tool in missing], ["java"])


class LogNameTests(unittest.TestCase):
    """Check per-step log names cannot collide or escape the log dir."""

    def test_dash_escaping_avoids_collisions(self) -> None:
        """Ids differing by dash/colon placement map to distinct logs."""
        self.assertNotEqual(zxcp_ci._log_name("a:b-c"), zxcp_ci._log_name("a:b:c"))
        self.assertEqual(zxcp_ci._log_name("a:b"), "a-b.log")

    def test_step_id_traversal_rejected(self) -> None:
        """Step ids with path separators are rejected at construction."""
        with self.assertRaises(ValueError):
            Step(id="../evil", cmd=("true",), cwd=Path("."))
        with self.assertRaises(ValueError):
            Step(id="", cmd=("true",), cwd=Path("."))


class PlainSnapshotTests(unittest.TestCase):
    """Check exact plain-mode lines for a mixed run."""

    def test_plain_snapshot_exact_lines(self) -> None:
        """Plain lines and SUMMARY match the snapshot exactly."""
        out, err = io.StringIO(), io.StringIO()
        reporter = zxcp_ci.PlainReporter(out=out, err=err)
        steps = [
            make_step("a:one"),
            make_step("a:two", rerun="uv run scripts/check.py --only a:two"),
            make_step("a:three", skip_reason="no changes"),
        ]
        results = [
            StepResult(step=steps[0], status="pass", exit_code=0, seconds=0.25),
            StepResult(
                step=steps[1],
                status="fail",
                exit_code=7,
                seconds=0.25,
                output="boom\n",
                log=Path("target/zxcp-check/a-two.log"),
            ),
            StepResult(
                step=steps[2],
                status="skip",
                exit_code=None,
                seconds=0.0,
                skip_reason="no changes",
            ),
        ]
        for result in results:
            reporter.step_end(result)
        reporter.summary(results, 0.5)
        self.assertEqual(
            out.getvalue(),
            "PASS a:one 0.25s\n"
            f"FAIL a:two 0.25s exit=7 log={Path('target/zxcp-check/a-two.log')} "
            "rerun=uv run scripts/check.py --only a:two\n"
            "SKIP a:three 0.00s (no changes)\n"
            "SUMMARY passed=1 skipped=1 failed=1 in 0.50s\n",
        )


class DurationFormatTests(unittest.TestCase):
    """Check the compact duration table."""

    def test_duration_table(self) -> None:
        """Milliseconds, seconds, and minutes formats match the spec."""
        cases = [
            (0.0, "0ms"),
            (0.042, "42ms"),
            (0.42, "420ms"),
            (7.9, "7.9s"),
            (1.0, "1.0s"),
            (42.0, "42s"),
            (59.6, "60s"),
            (61.0, "1m 01s"),
            (80.0, "1m 20s"),
            (600.0, "10m 00s"),
        ]
        for seconds, expected in cases:
            with self.subTest(seconds=seconds):
                self.assertEqual(zxcp_ci.format_duration(seconds), expected)


class PrettyRestyleTests(unittest.TestCase):
    """Check grouped pretty output, live line, verdict, ASCII fallback."""

    def _reporter(self, out: object, err: object) -> object:
        """Build a pretty reporter for tests.

        Args:
            out: Output stream.
            err: Error stream.

        Returns:
            A PrettyReporter.
        """
        return zxcp_ci.PrettyReporter(
            out=out,  # type: ignore[arg-type]
            err=err,  # type: ignore[arg-type]
            environ={},
        )

    def test_grouped_headings_symbols_and_verdict(self) -> None:
        """Steps group under scope headings; verdict shows slowest pct."""
        out, err = io.StringIO(), io.StringIO()
        reporter = self._reporter(out, err)
        py = make_step("python:unittest")
        rs = make_step("rust:clippy")
        one = StepResult(step=py, status="pass", exit_code=0, seconds=1.0)
        big = StepResult(step=rs, status="pass", exit_code=0, seconds=3.0)
        reporter.step_start(py, 1, 2)
        reporter.step_end(one)
        reporter.step_start(rs, 2, 2)
        reporter.step_end(big)
        reporter.summary([one, big], 4.0)
        text = out.getvalue()
        self.assertNotIn("[1/2]", text)
        self.assertIn("\nPython\n", "\n" + text)
        self.assertIn("\nRust\n", text)
        self.assertIn("✓", text)
        self.assertIn("slowest: rust:clippy (75%)", text)
        self.assertIn("2 passed in 4.0s", text)

    def test_failure_verdict_and_block(self) -> None:
        """Failures print tail then aligned log/rerun/fix lines."""
        out, err = io.StringIO(), io.StringIO()
        reporter = self._reporter(out, err)
        step = make_step(
            "rust:fmt",
            fix=("cargo", "fmt", "--all"),
            rerun="uv run scripts/check.py --only rust:fmt",
        )
        output = "".join(f"line {n}\n" for n in range(50))
        result = StepResult(
            step=step,
            status="fail",
            exit_code=1,
            seconds=0.5,
            output=output,
            log=Path("target/zxcp-check/rust-fmt.log"),
        )
        reporter.step_start(step, 1, 1)
        reporter.step_end(result)
        reporter.summary([result], 0.5)
        err_text = err.getvalue()
        self.assertIn("line 49", err_text)
        self.assertNotIn("line 0\n", err_text)
        self.assertIn("full log: target/zxcp-check/rust-fmt.log", err_text)
        self.assertIn("rerun:    uv run scripts/check.py --only rust:fmt", err_text)
        self.assertIn("fix:      cargo fmt --all", err_text)
        self.assertIn("✗ 1 failed, 0 skipped, 0 passed in 500ms", out.getvalue())

    def test_live_line_replaced_in_place_no_counter(self) -> None:
        """TTY live line is overwritten by exactly one final step line."""
        out, err = FakeStream(tty=True), io.StringIO()
        reporter = self._reporter(out, err)
        step = make_step("a:slow")
        reporter.step_start(step, 3, 9)
        reporter.step_end(StepResult(step=step, status="pass", exit_code=0, seconds=0.1))
        text = out.getvalue()
        self.assertNotIn("[3/9]", text)
        rendered = [part.split("\r")[-1] for part in text.split("\n")]
        slow_lines = [line for line in rendered if "slow" in line]
        self.assertEqual(len(slow_lines), 1)
        self.assertIn("✓", slow_lines[0])
        self.assertEqual(text.count("\x1b[?25l"), 1)
        self.assertEqual(text.count("\x1b[?25h"), 1)

    def test_ascii_fallback_symbols(self) -> None:
        """An ascii-encoded stream gets ok/FAIL/- symbols."""
        raw = io.BytesIO()
        out = io.TextIOWrapper(raw, encoding="ascii", errors="strict")
        reporter = self._reporter(out, io.StringIO())
        step = make_step("a:one")
        reporter.step_start(step, 1, 2)
        reporter.step_end(StepResult(step=step, status="pass", exit_code=0, seconds=0.1))
        failed = make_step("a:two")
        reporter.step_start(failed, 2, 2)
        reporter.step_end(
            StepResult(step=failed, status="fail", exit_code=1, seconds=0.1, output="x")
        )
        reporter.summary([], 0.2)
        out.flush()
        text = raw.getvalue().decode("ascii")
        self.assertIn("ok one", text)
        self.assertIn("FAIL two", text)

    def test_cursor_balanced_on_cancelled(self) -> None:
        """A cancelled step end shows the cursor exactly once."""
        out, err = FakeStream(tty=True), io.StringIO()
        reporter = self._reporter(out, err)
        step = make_step("a:slow")
        reporter.step_start(step, 1, 1)
        reporter.step_end(StepResult(step=step, status="cancelled", exit_code=None, seconds=0.0))
        self.assertEqual(out.getvalue().count("\x1b[?25l"), 1)
        self.assertEqual(out.getvalue().count("\x1b[?25h"), 1)

    def test_no_cursor_bytes_plain_github(self) -> None:
        """Plain/GitHub reporters emit no cursor control bytes."""
        step = make_step("a:slow")
        result = StepResult(step=step, status="pass", exit_code=0, seconds=0.1)
        for reporter_type in (zxcp_ci.PlainReporter, zxcp_ci.GithubReporter):
            out = io.StringIO()
            reporter = reporter_type(out=out, err=io.StringIO())
            reporter.step_start(step, 1, 1)
            reporter.step_end(result)
            self.assertNotIn("\x1b[?25", out.getvalue())


class GithubSurrogateTests(unittest.TestCase):
    """Check github format survives non-UTF-8 output on strict stdout."""

    def test_github_reporter_strict_stream_unit(self) -> None:
        """GithubReporter writes surrogateescaped text to a strict stream."""
        import io as _io

        strict_out = _io.TextIOWrapper(_io.BytesIO(), encoding="utf-8", errors="strict")
        reporter = zxcp_ci.GithubReporter(out=strict_out, err=io.StringIO())
        step = make_step("a:bad")
        reporter.step_start(step, 1, 1)
        result = StepResult(
            step=step,
            status="fail",
            exit_code=1,
            seconds=0.1,
            output="\udcff\udcfe caf\udce9\n",
        )
        reporter.step_end(result)
        reporter.summary([result], 0.1)
        strict_out.flush()
        text = strict_out.buffer.getvalue()
        self.assertIn(b"::group::a:bad", text)
        self.assertIn(b"\xff\xfe", text)
        self.assertIn(b"### check.py", text)

    def test_github_real_child_non_utf8(self) -> None:
        """A real non-UTF-8 child in github format exits 1 with a summary."""

        scripts_dir = Path(__file__).resolve().parent.parent
        driver_code = (
            "import sys\n"
            f"sys.path.insert(0, {str(scripts_dir)!r})\n"
            "import zxcp_ci\n"
            "from pathlib import Path\n"
            "step = zxcp_ci.Step(id='a:bad', "
            "cmd=(sys.executable, '-c', "
            "\"import sys; sys.stdout.buffer.write(b'\\\\xff\\\\xfe caf\\\\xe9\\\\n'); "
            "sys.exit(1)\"), cwd=Path('.'))\n"
            "reporter = zxcp_ci.GithubReporter()\n"
            "_results, code = zxcp_ci.run_steps([step], zxcp_ci.SubprocessRunner(), reporter)\n"
            "print('CODE', code, flush=True)\n"
            "sys.exit(code)\n"
        )
        completed = subprocess.run(
            [sys.executable, "-c", driver_code],
            capture_output=True,
            timeout=30,
            check=False,
        )
        stdout = completed.stdout.decode("utf-8", "surrogateescape")
        stderr = completed.stderr.decode("utf-8", "surrogateescape")
        self.assertEqual(completed.returncode, 1)
        self.assertNotIn("Traceback", stderr)
        self.assertIn("::group::a:bad", stdout)
        self.assertIn("### check.py", stdout)
        self.assertIn("CODE 1", stdout)

    def test_step_summary_file_surrogateescape(self) -> None:
        """GITHUB_STEP_SUMMARY append keeps surrogateescaped bytes."""
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "summary.md"
            reporter = zxcp_ci.GithubReporter(
                out=io.StringIO(),
                err=io.StringIO(),
                step_summary_path=path,
            )
            step = make_step("a:b\udcff")
            result = StepResult(
                step=step,
                status="fail",
                exit_code=1,
                seconds=0.1,
                output="\udcff\udcfe\n",
            )
            reporter.step_end(result)
            reporter.summary([result], 0.1)
            data = path.read_bytes()
        self.assertIn(b"### check.py", data)
        self.assertIn(b"a:b\xff", data)

    def test_workflow_and_jvm_icons(self) -> None:
        """Workflow uses the gear glyph; JVM uses the requested glyph."""
        out, err = FakeStream(tty=True), io.StringIO()
        reporter = zxcp_ci.PrettyReporter(out=out, err=err, environ={})
        for step_id in ("workflow:actionlint", "jvm:gradle"):
            step = make_step(step_id)
            reporter.step_start(step, 1, 2)
            reporter.step_end(StepResult(step=step, status="pass", exit_code=0, seconds=0.1))
        text = out.getvalue()
        self.assertIn("\u2699 Workflow", text)
        self.assertEqual(ord(zxcp_ci.SCOPE_TITLES["jvm"][0]), 0xE256)
        self.assertIn(chr(0xE256) + " JVM", text)


class SpinnerPollTests(unittest.TestCase):
    """Check poll-driven spinner animation on the live line."""

    def test_poll_spinner_frames_and_single_final_line(self) -> None:
        """A slow real step animates frames then settles to one final line."""

        out, err = FakeStream(tty=True), io.StringIO()
        reporter = zxcp_ci.PrettyReporter(out=out, err=err, color=True, environ={})
        step = Step(
            id="python:unittest",
            cmd=(sys.executable, "-c", "import time; time.sleep(0.35)"),
            cwd=Path("."),
        )
        _results, code = zxcp_ci.run_steps([step], zxcp_ci.SubprocessRunner(), reporter)
        text = out.getvalue()
        self.assertEqual(code, 0)
        frames = [g for g in zxcp_ci.SPINNER_FRAMES if g in text]
        self.assertGreaterEqual(len(frames), 2)
        rendered = [part.split("\r")[-1] for part in text.split("\n")]
        unittest_lines = [
            line for line in rendered if "unittest" in line and "slowest" not in line
        ]
        self.assertEqual(len(unittest_lines), 1)
        self.assertIn("✓", unittest_lines[0])
        self.assertNotIn("[1/1]", text)
        self.assertLess(text.index("\x1b[?25l"), text.index("⠋"))
        self.assertEqual(text.count("\x1b[?25h"), 1)

    def test_no_spinner_or_cursor_when_not_live(self) -> None:
        """Non-TTY pretty emits no glyphs and no cursor sequences."""
        out, err = FakeStream(tty=False), io.StringIO()
        reporter = zxcp_ci.PrettyReporter(out=out, err=err, color=True, environ={})
        step = make_step("a:slow")
        reporter.step_start(step, 1, 1)
        reporter.step_end(StepResult(step=step, status="pass", exit_code=0, seconds=0.1))
        text = out.getvalue() + err.getvalue()
        for glyph in zxcp_ci.SPINNER_FRAMES:
            self.assertNotIn(glyph, text)
        self.assertNotIn("\x1b[?25", text)

    def test_verbose_disables_live_line(self) -> None:
        """PrettyReporter(live=False) shows headings but no live line."""
        out, err = FakeStream(tty=True), io.StringIO()
        reporter = zxcp_ci.PrettyReporter(out=out, err=err, color=True, environ={}, live=False)
        step = make_step("a:slow")
        reporter.step_start(step, 1, 1)
        reporter.step_end(StepResult(step=step, status="pass", exit_code=0, seconds=0.1))
        text = out.getvalue()
        self.assertNotIn("…", text)
        self.assertNotIn("\x1b[?25", text)
        self.assertIn("slow", text)


class ScopeIconTests(unittest.TestCase):
    """Check language icons in pretty scope headings."""

    def test_icons_on_utf8_tty(self) -> None:
        """UTF-8 TTY headings carry the nerd-font glyphs."""
        out, err = FakeStream(tty=True), io.StringIO()
        reporter = zxcp_ci.PrettyReporter(out=out, err=err, environ={})
        for step_id in ("python:unittest", "rust:fmt"):
            step = make_step(step_id)
            reporter.step_start(step, 1, 2)
            reporter.step_end(StepResult(step=step, status="pass", exit_code=0, seconds=0.1))
        text = out.getvalue()
        self.assertIn("\ue73c Python", text)
        self.assertIn("\ue7a8 Rust", text)
        self.assertEqual(text.count("Python"), 1)
        self.assertEqual(text.count("Rust"), 1)

    def test_plain_names_on_ascii_stream(self) -> None:
        """Ascii streams fall back to plain heading names."""
        raw = io.BytesIO()
        out = io.TextIOWrapper(raw, encoding="ascii", errors="strict")
        reporter = zxcp_ci.PrettyReporter(out=out, err=io.StringIO(), environ={})
        step = make_step("python:unittest")
        reporter.step_start(step, 1, 1)
        reporter.step_end(StepResult(step=step, status="pass", exit_code=0, seconds=0.1))
        out.flush()
        text = raw.getvalue().decode("ascii")
        self.assertIn("\nPython\n", "\n" + text)
        self.assertNotIn("\ue73c", text)

    def test_plain_names_when_not_tty(self) -> None:
        """Non-TTY pretty headings have no icons."""
        out, err = FakeStream(tty=False), io.StringIO()
        reporter = zxcp_ci.PrettyReporter(out=out, err=err, environ={})
        step = make_step("rust:fmt")
        reporter.step_start(step, 1, 1)
        reporter.step_end(StepResult(step=step, status="pass", exit_code=0, seconds=0.1))
        self.assertIn("\nRust\n", "\n" + out.getvalue())
        self.assertNotIn("\ue7a8", out.getvalue())


if __name__ == "__main__":
    unittest.main()
