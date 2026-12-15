# SPDX-License-Identifier: GPL-3.0-or-later

"""Shared helpers for the gate and build scripts (sibling-imported)."""

from __future__ import annotations

import argparse
import codecs
import json
import math
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
from collections.abc import Callable, Mapping
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import BinaryIO, Protocol, TextIO

EXIT_OK = 0
EXIT_FAIL = 1
EXIT_USAGE = 2
EXIT_ENV = 3
EXIT_INTERRUPTED = 130


def is_windows() -> bool:
    """Return whether the current platform is Windows.

    Returns:
        True when running on Windows, based on ``os.name``.
    """
    return os.name == "nt"


def repo_root() -> Path:
    """Return the repository root for this checkout.

    Returns:
        The parent directory of the directory holding this module.
    """
    return Path(__file__).resolve().parent.parent


def gradle_wrapper_path(project_dir: Path, windows: bool | None = None) -> Path:
    """Return the Gradle wrapper path for a project directory.

    Args:
        project_dir: Directory that holds the Gradle wrapper.
        windows: Windows form; defaults to the current platform.

    Returns:
        Path to ``gradlew.bat`` on Windows, otherwise to ``gradlew``.
    """
    if windows is None:
        windows = is_windows()
    name = "gradlew.bat" if windows else "gradlew"
    return project_dir / name


def gradle_wrapper_command(
    project_dir: Path, *args: str, windows: bool | None = None
) -> list[str]:
    """Return the command that runs the Gradle wrapper with the given tasks.

    Windows: run via ``COMSPEC``; cwd is set by the caller, so no quoting.

    Args:
        project_dir: Directory that holds the Gradle wrapper.
        args: Gradle task names to run.
        windows: Windows form; defaults to the current platform.

    Returns:
        The full argument list for ``subprocess.Popen``.
    """
    if windows is None:
        windows = is_windows()
    wrapper = gradle_wrapper_path(project_dir, windows=windows)
    if windows:
        return [os.environ.get("COMSPEC", "cmd.exe"), "/c", wrapper.name, *args]
    return [str(wrapper), *args]


def clamp_exit_code(code: int) -> int:
    """Clamp a child exit code to a process exit code.

    Raw codes stay in results/events; only the process status clamps.

    Args:
        code: Exit code reported for a child process.

    Returns:
        Zero when the child passed, otherwise one.
    """
    return EXIT_OK if code == 0 else EXIT_FAIL


def process_exit_code(results: list[StepResult]) -> int:
    """Return the process exit code for a finished run.

    Args:
        results: Step results in run order.

    Returns:
        130 when any step was cancelled by Ctrl-C, three when any
        step failed for an environment reason or timed out, one when
        any step failed, otherwise zero.
    """
    if any(result.status == "cancelled" for result in results):
        return EXIT_INTERRUPTED
    if any(result.status in ("env", "timeout") for result in results):
        return EXIT_ENV
    if any(result.status == "fail" for result in results):
        return EXIT_FAIL
    return EXIT_OK


def color_enabled(environ: Mapping[str, str], stream: object) -> bool:
    """Return whether colored output is enabled.

    TTY + ``NO_COLOR`` unset; ``FORCE_COLOR`` overrides both.

    Args:
        environ: Environment mapping to read color settings from.
        stream: Output stream; must provide ``isatty`` to count as TTY.

    Returns:
        True when colored output should be emitted.
    """
    if "FORCE_COLOR" in environ:
        return environ["FORCE_COLOR"] != "0"
    if "NO_COLOR" in environ:
        return False
    isatty = getattr(stream, "isatty", None)
    return bool(isatty()) if callable(isatty) else False


def resolve_format(
    explicit: str | None,
    environ: Mapping[str, str],
    stream: object,
) -> str:
    """Resolve the reporter format name.

    Args:
        explicit: Format given on the command line, if any.
        environ: Environment mapping; ``GITHUB_ACTIONS=true`` selects
            the github format.
        stream: Primary output stream used for TTY detection.

    Returns:
        Explicit value unchanged (validated by argparse/make_reporter),
        else ``github`` on CI, ``pretty`` on a TTY, or ``plain``.
    """
    if explicit:
        return explicit
    if environ.get("GITHUB_ACTIONS") == "true":
        return "github"
    isatty = getattr(stream, "isatty", None)
    if callable(isatty) and isatty():
        return "pretty"
    return "plain"


@dataclass(frozen=True)
class Step:
    """One runnable gate or build step.

    Attributes:
        id: Stable step identifier such as ``rust:clippy``.
        cmd: Command and arguments to run without a shell.
        cwd: Working directory for the command.
        fix: Command that fixes the step in place, used with ``--fix``.
        hint: Short failure guidance shown with the result.
        rerun: Exact command that reruns only this step.
        skip_reason: When set, the step is reported skipped, not run.
    """

    id: str
    cmd: tuple[str, ...]
    cwd: Path
    fix: tuple[str, ...] | None = None
    hint: str = ""
    rerun: str = ""
    skip_reason: str = ""

    def __post_init__(self) -> None:
        """Validate the step id so log names cannot escape the log dir.

        Raises:
            ValueError: If the id is empty or contains a path separator.
        """
        if not self.id or "/" in self.id or "\\" in self.id or self.id in (".", ".."):
            raise ValueError(f"invalid step id: {self.id!r}")


@dataclass(frozen=True)
class StepResult:
    """The outcome of one step.

    Attributes:
        step: The step that produced this result.
        status: One of ``pass``, ``fail``, ``skip``, ``env``, ``timeout``,
            or ``cancelled``.
        exit_code: The child's real exit code, or ``None`` when no
            child ran or it was killed after a timeout.
        seconds: Wall-clock duration of the step.
        output: Captured output text, including live-streamed steps.
        log: Path of the per-step log file, when one was written.
        skip_reason: Why the step was skipped, for skip results.
        diagnostics: Short parsed failure locations, when available.
        diagnostics_truncated: How many diagnostics were omitted by cap.
    """

    step: Step
    status: str
    exit_code: int | None
    seconds: float
    output: str = ""
    log: Path | None = None
    skip_reason: str = ""
    diagnostics: tuple[dict[str, object], ...] = field(default_factory=tuple)
    diagnostics_truncated: int = 0


class Runner(Protocol):
    """Runs steps and returns their results."""

    def run(
        self,
        step: Step,
        *,
        fix: bool = False,
        timeout: float | None = None,
        on_tick: Callable[[], None] | None = None,
    ) -> StepResult:
        """Run one step.

        Args:
            step: Step to run.
            fix: Run the step's fix command when it defines one.
            timeout: Per-step timeout in seconds, or ``None``.
            on_tick: Called periodically while the child runs.

        Returns:
            The step result.
        """
        ...


MAX_CAPTURE_CHARS = 1_000_000


def _cap_output(output: str) -> str:
    """Bound captured output to a tail with a truncation marker.

    Args:
        output: Captured child output.

    Returns:
        Output unchanged if short, else marker + last
        ``MAX_CAPTURE_CHARS`` chars. Bounds retained/log size only;
        ``communicate()`` already buffered everything (peak uncapped).
    """
    if len(output) <= MAX_CAPTURE_CHARS:
        return output
    omitted = len(output) - MAX_CAPTURE_CHARS
    marker = f"[truncated output: {omitted} chars omitted, showing last {MAX_CAPTURE_CHARS}]\n"
    return marker + output[-MAX_CAPTURE_CHARS:]


def _kill_group(process: subprocess.Popen[str]) -> None:
    """Kill a child process group, falling back where killpg is absent.

    Args:
        process: The child process whose group should be killed.
    """
    if is_windows():
        try:
            result = subprocess.run(
                ["taskkill", "/PID", str(process.pid), "/T", "/F"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=2,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired):
            result = None
        if result is not None and result.returncode == 0:
            return
    else:
        killpg = getattr(os, "killpg", None)
        if killpg is not None:
            try:
                killpg(process.pid, signal.SIGKILL)
                return
            except OSError:
                pass
    try:
        process.kill()
    except OSError:
        pass


def _timeout_snapshot_text(expired: subprocess.TimeoutExpired) -> str:
    """Decode the output snapshot carried by a timeout exception.

    Text-mode ``Popen`` still reports timeout snapshots as bytes,
    so decode them with the capture encoding
    (``utf-8``/``surrogateescape``). ``stderr`` is ``None`` when
    merged into ``stdout`` and contributes nothing then.

    Args:
        expired: Exception raised when the deadline passes.

    Returns:
        Decoded snapshot text, empty when no snapshot was kept.
    """
    parts: list[str] = []
    for value in (expired.output, expired.stderr):
        if isinstance(value, bytes):
            parts.append(value.decode("utf-8", "surrogateescape"))
        elif isinstance(value, str):
            parts.append(value)
    return "".join(parts)


def _collect_after_kill(process: subprocess.Popen[str], partial: str, *, verbose: bool) -> str:
    """Collect a killed child's remaining output within a short grace.

    An escaped grandchild holding the pipe must not block forever:
    after grace, close the pipe and return partial output.

    Args:
        process: The killed child process.
        partial: Output collected before the timeout expired.
        verbose: Whether output is tee-captured by reader threads;
            ``partial`` is their snapshot.

    Returns:
        Whatever output was collected.
    """
    if verbose:
        try:
            process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            try:
                process.kill()
            except OSError:
                pass
            try:
                process.wait(timeout=1)
            except subprocess.TimeoutExpired:
                pass
        return partial
    try:
        output, _ = process.communicate(timeout=2)
        return output or partial
    except subprocess.TimeoutExpired as second:
        # On Windows the reader thread holds the pipe while reading, so
        # closing here can block until a surviving descendant exits. The
        # daemon reader closes the pipe itself once it sees end of file.
        if process.stdout is not None and not is_windows():
            try:
                process.stdout.close()
            except OSError:
                pass
        try:
            process.kill()
        except OSError:
            pass
        try:
            process.wait(timeout=1)
        except subprocess.TimeoutExpired:
            pass
        second_output = _timeout_snapshot_text(second)
        if second_output:
            return second_output
        return partial


def _tee_stream(
    stream: BinaryIO,
    dest: TextIO,
    captured: list[str],
    lock: threading.Lock,
    stop: threading.Event | None = None,
) -> None:
    """Stream one child pipe to ``dest`` while appending to ``captured``.

    Chunks are read raw (no newline translation, partial lines stream
    live) and decoded incrementally, matching the non-verbose decode.
    Once ``stop`` is set, further chunks are discarded so a thread
    that outlives its step cannot write into a later step's output. The
    check repeats under ``lock`` before capture and again before the
    dest write, so a chunk decoded before stop was set but waiting for
    the lock is discarded whole. A write already in progress when stop
    is set cannot be retracted.

    Args:
        stream: Child pipe to read.
        dest: Stream receiving each chunk as it arrives.
        captured: Shared capture list, appended under ``lock``.
        lock: Guards ``captured`` against the sibling tee thread.
        stop: Set when the step has finished and teeing must cease.
    """
    safe = _SafeTextStream(dest)
    decoder = codecs.getincrementaldecoder("utf-8")("surrogateescape")
    read_chunk = getattr(stream, "read1", stream.read)
    try:
        while True:
            chunk = read_chunk(8192)
            if not chunk:
                break
            if stop is not None and stop.is_set():
                break
            text = decoder.decode(chunk)
            if text:
                with lock:
                    if stop is not None and stop.is_set():
                        break
                    captured.append(text)
                if stop is not None and stop.is_set():
                    break
                try:
                    safe.write(text)
                    safe.flush()
                except (OSError, ValueError):
                    pass
        tail = decoder.decode(b"", final=True)
        if tail and not (stop is not None and stop.is_set()):
            with lock:
                if stop is not None and stop.is_set():
                    tail = ""
                else:
                    captured.append(tail)
            if tail and not (stop is not None and stop.is_set()):
                try:
                    safe.write(tail)
                    safe.flush()
                except (OSError, ValueError):
                    pass
    except (OSError, ValueError):
        pass
    finally:
        try:
            stream.close()
        except OSError:
            pass


def _join_tee_threads(
    threads: list[threading.Thread], grace: float, stop: threading.Event | None = None
) -> None:
    """Give tee threads a bounded grace to drain their pipes to EOF.

    Threads still alive when the grace expires are told to stop:
    anything they read afterwards belongs to a pipe a grandchild is
    holding open, not to the finished step.

    Args:
        threads: Tee threads to wait for.
        grace: Total seconds to wait across all threads. An escaped
            grandchild holding a pipe must not block the runner forever.
        stop: Set to stop surviving tee threads after the grace.
    """
    deadline = time.monotonic() + grace
    for thread in threads:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        thread.join(timeout=remaining)
    if stop is not None and any(thread.is_alive() for thread in threads):
        stop.set()


def _captured_text(captured: list[str], lock: threading.Lock) -> str:
    """Return a snapshot of the tee capture list.

    Args:
        captured: Shared capture list.
        lock: Guards ``captured`` against the tee threads.

    Returns:
        The captured text so far.
    """
    with lock:
        return "".join(captured)


class SubprocessRunner:
    """``Popen`` runner: captured output, group kill on timeout.

    Live children are tracked so Ctrl-C kills instead of orphaning.
    """

    def __init__(self, verbose: bool = False) -> None:
        """Create a runner.

        Args:
            verbose: Stream command output live and capture it too.
        """
        self._verbose = verbose
        err_isatty = getattr(sys.stderr, "isatty", None)
        self._dim_echo = (
            bool(err_isatty()) if callable(err_isatty) else False
        ) and "NO_COLOR" not in os.environ
        self._active: set[subprocess.Popen[str]] = set()
        self._lock = threading.Lock()
        self._cancelled_event: threading.Event | None = None
        self._snapshot_taken = False
        self._kill_claimed: set[subprocess.Popen[str]] = set()

    def _wait_sliced(
        self,
        process: subprocess.Popen[str],
        timeout: float | None,
        on_tick: Callable[[], None] | None,
    ) -> int:
        """Wait in slices, ticking between them until done/deadline.

        Args:
            process: Child to wait for.
            timeout: Overall deadline in seconds, or ``None``.
            on_tick: Called after each expired slice.

        Returns:
            The child exit code.

        Raises:
            subprocess.TimeoutExpired: When the deadline passes.
        """
        deadline = None if timeout is None else time.monotonic() + timeout
        while True:
            slice_seconds = timeout if on_tick is None else 0.1
            if on_tick is not None and deadline is not None:
                slice_seconds = min(slice_seconds, max(0.001, deadline - time.monotonic()))
            try:
                return process.wait(timeout=slice_seconds)
            except subprocess.TimeoutExpired:
                if deadline is not None and time.monotonic() >= deadline:
                    raise
                if on_tick is not None:
                    on_tick()

    def _communicate_sliced(
        self,
        process: subprocess.Popen[str],
        timeout: float | None,
        on_tick: Callable[[], None] | None,
    ) -> str:
        """Communicate in slices, ticking between them until done.

        Args:
            process: Child to drain.
            timeout: Overall deadline in seconds, or ``None``.
            on_tick: Called after each expired slice.

        Returns:
            Captured output text.

        Raises:
            subprocess.TimeoutExpired: When the deadline passes.
        """
        deadline = None if timeout is None else time.monotonic() + timeout
        while True:
            slice_seconds = timeout if on_tick is None else 0.1
            if on_tick is not None and deadline is not None:
                slice_seconds = min(slice_seconds, max(0.001, deadline - time.monotonic()))
            try:
                output, _ = process.communicate(timeout=slice_seconds)
                return output
            except subprocess.TimeoutExpired:
                if deadline is not None and time.monotonic() >= deadline:
                    raise
                if on_tick is not None:
                    on_tick()

    def _bind_cancellation(self, cancelled: threading.Event) -> None:
        """Bind a run's cancellation event for registration checks.

        Called by ``install_sigint_handler`` on the main thread before
        any step runs, never from the handler itself.

        Args:
            cancelled: Event set when Ctrl-C is received.
        """
        with self._lock:
            self._cancelled_event = cancelled
            self._snapshot_taken = False

    def _kill_once(self, process: subprocess.Popen[str]) -> None:
        """Kill a child unless a cleanup path already claimed it.

        The claim is taken under ``_lock`` together with the snapshot
        in ``kill_active`` and the check at registration, so exactly
        one path kills each child.

        Args:
            process: The child to kill at most once.
        """
        with self._lock:
            if process in self._kill_claimed:
                return
            self._kill_claimed.add(process)
        _kill_group(process)

    def kill_active(self) -> None:
        """Kill every currently running child process group.

        Taking the snapshot also records that cancellation cleanup
        began: children registered afterwards kill themselves at
        registration instead of waiting for a snapshot that already
        passed.
        """
        with self._lock:
            self._snapshot_taken = True
            active = [p for p in self._active if p not in self._kill_claimed]
            self._kill_claimed.update(active)
        for process in active:
            _kill_group(process)

    def run(
        self,
        step: Step,
        *,
        fix: bool = False,
        timeout: float | None = None,
        on_tick: Callable[[], None] | None = None,
    ) -> StepResult:
        """Run one step as a child process.

        Skip/env classification is ``run_steps``' job, not this runner's.

        Args:
            step: Step to run.
            fix: Run the step's fix command when it defines one.
            timeout: Per-step timeout in seconds, or ``None``.
            on_tick: Called between wait slices while the child runs.

        Returns:
            The step result with the child's real exit code.
        """
        started = time.monotonic()

        def finish(status: str, code: int | None, output: str = "") -> StepResult:
            """Build a result for this step.

            Args:
                status: Outcome status word.
                code: Real child exit code, or ``None``.
                output: Captured output text.

            Returns:
                The step result.
            """
            return StepResult(
                step=step,
                status=status,
                exit_code=code,
                seconds=time.monotonic() - started,
                output=output,
            )

        if timeout is not None and not math.isfinite(timeout):
            return finish("env", None, f"invalid timeout: {timeout}")
        command = list(step.fix) if fix and step.fix else list(step.cmd)
        if not command:
            return finish("env", None, f"empty command for step {step.id}")
        kill_now = False
        captured: list[str] = []
        capture_lock = threading.Lock()
        tee_stop = threading.Event()
        tee_threads: list[threading.Thread] = []
        process: subprocess.Popen[str] | None = None
        try:
            if self._verbose:
                echo = f"  $ {' '.join(command)}"
                if self._dim_echo:
                    echo = f"\033[2m{echo}\033[0m"
                print(echo, file=sys.stderr, flush=True)
                process = subprocess.Popen(
                    command,
                    cwd=step.cwd,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    start_new_session=True,
                )
                for stream, dest in (
                    (process.stdout, sys.stdout),
                    (process.stderr, sys.stderr),
                ):
                    if stream is None:
                        continue
                    thread = threading.Thread(
                        target=_tee_stream,
                        args=(stream, dest, captured, capture_lock, tee_stop),
                        daemon=True,
                    )
                    thread.start()
                    tee_threads.append(thread)
            else:
                process = subprocess.Popen(
                    command,
                    cwd=step.cwd,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    encoding="utf-8",
                    errors="surrogateescape",
                    start_new_session=True,
                )
        except OSError as error:
            return finish("env", None, f"{' '.join(command)}: {error}")
        except KeyboardInterrupt:
            # The child may already exist while registration has not run yet;
            # claim its one kill here instead of orphaning it.
            if process is not None:
                self._kill_once(process)
                with self._lock:
                    self._kill_claimed.discard(process)
            if self._verbose:
                _join_tee_threads(tee_threads, grace=2, stop=tee_stop)
            raise
        try:
            with self._lock:
                cancelled = self._snapshot_taken or (
                    self._cancelled_event is not None and self._cancelled_event.is_set()
                )
                if cancelled:
                    self._kill_claimed.add(process)
                    kill_now = True
                else:
                    self._active.add(process)
            if kill_now:
                _kill_group(process)
            try:
                if self._verbose:
                    returncode = self._wait_sliced(process, timeout, on_tick)
                    _join_tee_threads(tee_threads, grace=2, stop=tee_stop)
                    output = _captured_text(captured, capture_lock)
                else:
                    output = self._communicate_sliced(process, timeout, on_tick)
                    returncode = process.returncode
            except subprocess.TimeoutExpired as expired:
                partial = _timeout_snapshot_text(expired)
                self._kill_once(process)
                if self._verbose:
                    partial = _captured_text(captured, capture_lock) or partial
                output = _collect_after_kill(process, partial, verbose=self._verbose)
                if self._verbose:
                    _join_tee_threads(tee_threads, grace=2, stop=tee_stop)
                    output = _captured_text(captured, capture_lock) or output
                killed_code = process.returncode
                raw = killed_code if killed_code not in (0, None) else None
                return finish("timeout", raw, _cap_output(output or ""))
        except KeyboardInterrupt:
            self._kill_once(process)
            if self._verbose:
                _join_tee_threads(tee_threads, grace=2, stop=tee_stop)
            raise
        finally:
            with self._lock:
                self._active.discard(process)
                self._kill_claimed.discard(process)
        status = "pass" if returncode == 0 else "fail"
        return finish(status, returncode, _cap_output(output))


class Reporter(Protocol):
    """Receives run events and renders them for a human or a machine."""

    def step_start(self, step: Step, index: int, total: int) -> None:
        """Report that a step is starting.

        Args:
            step: Step that is starting.
            index: 1-based position of the step in the run.
            total: Total number of steps in the run.
        """
        ...

    def step_end(self, result: StepResult) -> None:
        """Report a finished step.

        Args:
            result: The step result.
        """
        ...

    def note(self, text: str) -> None:
        """Report a standalone note line.

        Args:
            text: Note text to show.
        """
        ...

    def fixed_files(self, files: list[str]) -> None:
        """Report files changed by ``--fix`` during this run.

        Args:
            files: Repository-relative paths this run fixed.
        """
        ...

    def summary(self, results: list[StepResult], seconds: float) -> None:
        """Report the overall run summary.

        Args:
            results: All step results in run order.
            seconds: Total wall-clock duration of the run.
        """
        ...


def _status_word(result: StepResult) -> str:
    """Return the display word for a step result status.

    Args:
        result: Step result to label.

    Returns:
        Uppercase display word such as ``PASS`` or ``FAIL``.
    """
    return {
        "pass": "PASS",
        "fail": "FAIL",
        "skip": "SKIP",
        "env": "ENV",
        "timeout": "TIMEOUT",
        "cancelled": "CANCELLED",
    }.get(result.status, result.status.upper())


class _SafeTextStream:
    """Strict streams raise on surrogates; fall back to raw bytes."""

    def __init__(self, stream: TextIO) -> None:
        """Wrap a text stream.

        Args:
            stream: Underlying text stream.
        """
        self._stream = stream

    def write(self, text: str) -> int:
        """Write text, encoding surrogates when the stream is strict.

        Args:
            text: Text to write.

        Returns:
            Number of characters written by the underlying stream.
        """
        try:
            return self._stream.write(text)
        except UnicodeEncodeError:
            buffer = getattr(self._stream, "buffer", None)
            if buffer is not None:
                return buffer.write(text.encode("utf-8", "surrogateescape"))
            return self._stream.write(text.encode("utf-8", "backslashreplace").decode("utf-8"))

    def flush(self) -> None:
        """Flush the underlying stream."""
        self._stream.flush()

    def __getattr__(self, name: str) -> object:
        """Delegate all other attributes to the wrapped stream.

        Args:
            name: Attribute to look up.

        Returns:
            The underlying attribute.
        """
        return getattr(self._stream, name)


def help_formatter(prog: str) -> argparse.RawDescriptionHelpFormatter:
    """Build the shared argparse formatter (width <= 100, terminal-aware).

    Args:
        prog: Program name for the usage line.

    Returns:
        A formatter honoring ``COLUMNS`` up to 100 columns.
    """
    width = min(100, shutil.get_terminal_size((80, 20)).columns)
    return argparse.RawDescriptionHelpFormatter(prog, width=width, max_help_position=24)


def format_duration(seconds: float) -> str:
    """Format a duration compactly: ``42ms``, ``7.9s``, ``42s``, ``1m 07s``.

    Args:
        seconds: Duration in seconds.

    Returns:
        The formatted duration.
    """
    if seconds < 1:
        millis = round(seconds * 1000)
        return f"{millis}ms" if millis < 1000 else "1.0s"
    if seconds < 10:
        return f"{seconds:.1f}s"
    if seconds < 60:
        return f"{round(seconds)}s"
    minutes = int(seconds // 60)
    rest = round(seconds - minutes * 60)
    if rest == 60:
        minutes += 1
        rest = 0
    return f"{minutes}m {rest:02d}s"


def _short_name(step_id: str) -> str:
    """Return the part of a step id after the scope colon.

    Args:
        step_id: Stable step identifier.

    Returns:
        The short step name.
    """
    return step_id.split(":", 1)[1] if ":" in step_id else step_id


def symbols_for(stream: object) -> tuple[str, str, str]:
    """Return (pass, fail, skip) symbols for a stream's encoding.

    Args:
        stream: Output stream to probe.

    Returns:
        Unicode symbols, or ASCII fallbacks when the stream encoding
        cannot encode them.
    """
    encoding = str(getattr(stream, "encoding", "") or "").lower().replace("-", "")
    if "ascii" in encoding:
        return "ok", "FAIL", "-"
    return "✓", "✗", "○"


_symbols_for = symbols_for

SCOPE_TITLES: dict[str, tuple[str, str]] = {
    "python": ("\ue73c", "Python"),
    "rust": ("\ue7a8", "Rust"),
    "jvm": ("", "JVM"),
    "workflow": ("\u2699", "Workflow"),
    "bridge": ("", "Bridge"),
}

SPINNER_FRAMES: tuple[str, ...] = (
    "⠋",
    "⠙",
    "⠹",
    "⠸",
    "⠼",
    "⠴",
    "⠦",
    "⠧",
    "⠇",
    "⠏",
)

COLOR_GREEN = "32"
COLOR_RED = "31"
COLOR_DIM = "2"
COLOR_BOLD = "1"
FAILURE_LABEL_WIDTH = 9


def scope_heading(scope: str, *, icons: bool, stream: object) -> str:
    """Build a scope heading, with nerd-font icon when supported.

    Args:
        scope: Scope name (step id prefix).
        icons: Whether icons are allowed (TTY live contexts only).
        stream: Output stream probed for glyph encodability.

    Returns:
        Heading text such as ``\ue73c Python`` or plain ``Python``.
    """
    glyph, name = SCOPE_TITLES.get(scope, ("", scope.capitalize()))
    if icons and glyph:
        encoding = str(getattr(stream, "encoding", "") or "utf-8")
        try:
            glyph.encode(encoding)
        except (UnicodeEncodeError, LookupError):
            return name
        return f"{glyph} {name}"
    return name


def step_name_width(steps: list[Step]) -> int:
    """Compute the common step-name padding width for a run.

    Args:
        steps: Steps in the run.

    Returns:
        Length of the longest short step name.
    """
    return max((len(_short_name(step.id)) for step in steps), default=0)


def live_line(frame: str, step_id: str) -> str:
    """Build the live spinner line text.

    Args:
        frame: Current spinner frame glyph.
        step_id: Full stable step id.

    Returns:
        Live line text without a newline.
    """
    return f"{frame} {step_id}"


def verdict_text(
    results: list[StepResult],
    seconds: float,
    *,
    symbols: tuple[str, str, str],
    paint: Callable[[str, str], str],
) -> str:
    """Build the shared verdict sentence for a run.

    Args:
        results: All step results in run order.
        seconds: Total wall-clock duration.
        symbols: (pass, fail, skip) symbols for the stream.
        paint: Callable wrapping text in an ANSI color code.

    Returns:
        ``✓ N passed in <t> · slowest: <id> (<pct>%)`` on success,
        else ``✗ F failed, S skipped, P passed in <t>``.
    """
    ok_symbol, fail_symbol, _skip_symbol = symbols
    counts = _status_counts(results)
    failed = _failed_count(counts)
    duration = format_duration(seconds)
    if failed == 0:
        slowest = max(results, key=lambda r: r.seconds, default=None)
        slowest_id = slowest.step.id if slowest else "-"
        percent = (
            round(100 * slowest.seconds / seconds) if slowest is not None and seconds > 0 else 0
        )
        separator = "·" if ok_symbol == "✓" else "-"
        return (
            f"{paint(COLOR_GREEN, ok_symbol)} {counts['pass']} passed "
            f"in {duration} {separator} slowest: {slowest_id} ({percent}%)"
        )
    return (
        f"{paint(COLOR_RED, fail_symbol)} {failed} failed, "
        f"{counts['skip']} skipped, {counts['pass']} passed in {duration}"
    )


def aligned_lines(pairs: list[tuple[str, str]]) -> str:
    """Format label/description pairs with a common label width.

    Args:
        pairs: (label, description) pairs in display order.

    Returns:
        Aligned lines, each ``"  <label padded>  <description>"``.
    """
    width = max((len(label) for label, _desc in pairs), default=0)
    return "\n".join(f"  {label:<{width}}  {desc}" for label, desc in pairs)


class PlainReporter:
    """One machine-parseable line per step, then a SUMMARY line."""

    def __init__(self, out: TextIO | None = None, err: TextIO | None = None) -> None:
        """Create a reporter.

        Args:
            out: Stream for step lines. Defaults to stdout.
            err: Stream for failure detail. Defaults to stderr.
        """
        self._out = _SafeTextStream(out if out is not None else sys.stdout)
        self._err = _SafeTextStream(err if err is not None else sys.stderr)

    def step_start(self, step: Step, index: int, total: int) -> None:
        """Do nothing (plain mode prints on finish).

        Args:
            step: Step that is starting.
            index: 1-based position of the step in the run.
            total: Total number of steps in the run.
        """
        del step, index, total

    def step_end(self, result: StepResult) -> None:
        """Print the step line, with key=value pairs on failure.

        Args:
            result: The step result.
        """
        word = {"pass": "PASS", "skip": "SKIP"}.get(result.status, "FAIL")
        line = f"{word} {result.step.id} {result.seconds:.2f}s"
        if result.status not in ("pass", "skip"):
            if result.exit_code is not None:
                line += f" exit={result.exit_code}"
            if result.log is not None:
                line += f" log={result.log}"
            if result.step.rerun:
                line += f" rerun={result.step.rerun}"
        elif result.status == "skip" and result.skip_reason:
            line += f" ({result.skip_reason})"
        print(line, file=self._out, flush=True)
        self._failure_detail(result)

    def _failure_detail(self, result: StepResult) -> None:
        """Print hint and log guidance for a failed step.

        Args:
            result: The step result.
        """
        if result.status in ("pass", "skip"):
            return
        for line in failure_lines(result):
            print(line, file=self._err, flush=True)

    def note(self, text: str) -> None:
        """Print a note line.

        Args:
            text: Note text to show.
        """
        print(text, file=self._out, flush=True)

    def fixed_files(self, files: list[str]) -> None:
        """Print one line per fixed file.

        Args:
            files: Repository-relative paths this run fixed.
        """
        for path in files:
            print(f"fixed: {path}", file=self._out, flush=True)

    def summary(self, results: list[StepResult], seconds: float) -> None:
        """Print the SUMMARY line.

        Args:
            results: All step results in run order.
            seconds: Total wall-clock duration of the run.
        """
        counts = _status_counts(results)
        failed = _failed_count(counts)
        print(
            f"SUMMARY passed={counts['pass']} skipped={counts['skip']} "
            f"failed={failed} in {seconds:.2f}s",
            file=self._out,
            flush=True,
        )


_DIAGNOSTIC_RE = re.compile(
    r"^(?P<path>\S+):(?P<line>\d+):(?P<col>\d+)(?::\s*(?P<msg>.*))?$", re.MULTILINE
)
_CLIPPY_LOCATION_RE = re.compile(
    r"^[ \t]*-->[ \t]*(?P<path>\S+?):(?P<line>\d+):(?P<col>\d+)", re.MULTILINE
)
_PANIC_LOCATION_RE = re.compile(r"panicked at (?P<path>\S+?):(?P<line>\d+):(?P<col>\d+)")
_DIAGNOSTIC_CODE_RE = re.compile(r"^(?P<code>[A-Z]+\d+)\s+(?P<msg>.*)$")


def parse_diagnostics(output: str, cap: int = 20) -> tuple[tuple[dict[str, object], ...], int]:
    """Parse short ``path:line:col`` diagnostics from captured output.

    Ruff ``path:line:col: CODE msg``, Clippy ``-->``, and panic
    locations; duplicates collapse. No gate command is changed.

    Args:
        output: Captured step output.
        cap: Maximum diagnostics to return.

    Returns:
        The first ``cap`` diagnostics and how many were truncated.
    """
    found: list[dict[str, object]] = []
    seen: set[tuple[str, str, str, str, str]] = set()

    def record(path: str, line: str, col: str, message: str) -> None:
        """Record one diagnostic unless it is a duplicate.

        Args:
            path: Source path.
            line: Line number as text.
            col: Column number as text.
            message: Diagnostic message, possibly with a code prefix.
        """
        code = ""
        match = _DIAGNOSTIC_CODE_RE.match(message)
        if match:
            code = match.group("code")
            message = match.group("msg")
        key = (path, line, col, code, message)
        if key in seen or "." not in path:
            return
        seen.add(key)
        found.append(
            {
                "path": path,
                "line": int(line),
                "col": int(col),
                "code": code,
                "message": message,
            }
        )

    for match in _DIAGNOSTIC_RE.finditer(output):
        record(
            match.group("path"),
            match.group("line"),
            match.group("col"),
            match.group("msg") or "",
        )
    for match in _CLIPPY_LOCATION_RE.finditer(output):
        record(match.group("path"), match.group("line"), match.group("col"), "")
    for match in _PANIC_LOCATION_RE.finditer(output):
        record(match.group("path"), match.group("line"), match.group("col"), "")
    truncated = max(0, len(found) - cap)
    return tuple(found[:cap]), truncated


def _with_diagnostics(result: StepResult) -> StepResult:
    """Attach parsed diagnostics to a failed result.

    Args:
        result: Finished step result.

    Returns:
        The result with diagnostics attached when it failed with output.
    """
    if result.status in ("pass", "skip") or not result.output:
        return result
    diagnostics, truncated = parse_diagnostics(result.output)
    if not diagnostics:
        return result
    return replace(result, diagnostics=diagnostics, diagnostics_truncated=truncated)


def failure_lines(result: StepResult) -> list[str]:
    """Build the human-readable detail lines for a failed step.

    Args:
        result: Step result to describe.

    Returns:
        Hint, diagnostics, tail (absent diagnostics or any with an
        empty message), then aligned full log/rerun/fix lines.
    """
    lines: list[str] = []
    if result.step.hint:
        lines.append(f"  hint: {result.step.hint}")
    show_tail = True
    if result.diagnostics:
        show_tail = any(not item.get("message") for item in result.diagnostics)
        for item in result.diagnostics:
            code = f"{item['code']} " if item.get("code") else ""
            lines.append(
                f"  {item['path']}:{item['line']}:{item['col']}: {code}{item['message']}".rstrip()
            )
        if result.diagnostics_truncated:
            lines.append(f"  ... and {result.diagnostics_truncated} more (see log)")
    if show_tail:
        output_lines = result.output.strip().splitlines()
        for line in output_lines[-40:]:
            lines.append(f"  {line}")
    if result.log is not None:
        lines.append(f"  {'full log:':<{FAILURE_LABEL_WIDTH}} {result.log}")
    if result.step.rerun:
        lines.append(f"  {'rerun:':<{FAILURE_LABEL_WIDTH}} {result.step.rerun}")
    if result.step.fix:
        lines.append(f"  {'fix:':<{FAILURE_LABEL_WIDTH}} {' '.join(result.step.fix)}")
    return lines


def _failed_count(counts: dict[str, int]) -> int:
    """Return the total number of failed results in a status count.

    Args:
        counts: Status counts from ``_status_counts``.

    Returns:
        The sum of the fail, env, timeout, and cancelled counts.
    """
    return counts["fail"] + counts["env"] + counts["timeout"] + counts["cancelled"]


def _status_counts(results: list[StepResult]) -> dict[str, int]:
    """Count step results by status.

    Args:
        results: Step results to count.

    Returns:
        Mapping of status name to count.
    """
    counts = {"pass": 0, "fail": 0, "skip": 0, "env": 0, "timeout": 0, "cancelled": 0}
    for result in results:
        if result.status in counts:
            counts[result.status] += 1
    return counts


def _log_name(step_id: str) -> str:
    """Return the log file name for a step id.

    Args:
        step_id: Stable step identifier.

    Returns:
        File name with ``-`` escaped as ``--`` and ``:`` replaced by ``-``.
    """
    return step_id.replace("-", "--").replace(":", "-") + ".log"


def _write_log(log_dir: Path, result: StepResult) -> StepResult:
    """Write captured step output to its log file.

    Args:
        log_dir: Directory that receives per-step logs.
        result: Step result whose output should be stored.

    Returns:
        The result with its log path attached.
    """
    if not result.output:
        return result
    try:
        log_dir.mkdir(parents=True, exist_ok=True)
        path = log_dir / _log_name(result.step.id)
        path.write_text(result.output, encoding="utf-8", errors="surrogateescape")
    except OSError as error:
        print(
            f"warning: cannot write log for {result.step.id}: {error}",
            file=sys.stderr,
            flush=True,
        )
        return result
    return replace(result, log=path)


def _nonrun_result(step: Step) -> StepResult | None:
    """Return the result for a step that must not be executed.

    Args:
        step: Step to classify.

    Returns:
        A skip or environment result, or ``None`` when the step runs.
    """
    if step.skip_reason:
        return StepResult(
            step=step,
            status="skip",
            exit_code=None,
            seconds=0.0,
            skip_reason=step.skip_reason,
        )
    return None


def finish_result(result: StepResult, log_dir: Path | None) -> StepResult:
    """Attach diagnostics and write the per-step log for a result.

    Args:
        result: Finished step result.
        log_dir: Log directory, or ``None`` to skip writing.

    Returns:
        The finished result with diagnostics and log attached.
    """
    result = _with_diagnostics(result)
    if log_dir is not None:
        result = _write_log(log_dir, result)
    return result


_finish_result = finish_result


def _run_one(
    step: Step,
    runner: Runner,
    *,
    fix: bool,
    timeout: float | None,
    log_dir: Path | None,
    on_tick: Callable[[], None] | None = None,
) -> StepResult:
    """Run one step unless it is classified skip/environment.

    Args:
        step: Step to run.
        runner: Runner that executes runnable steps.
        fix: Run fix commands where defined.
        timeout: Per-step timeout in seconds, or ``None``.
        log_dir: Log directory, or ``None``.
        on_tick: Poll callback passed to the runner, or ``None``.

    Returns:
        The finished step result.
    """
    plain = _nonrun_result(step)
    if plain is not None:
        return finish_result(plain, log_dir)
    return finish_result(runner.run(step, fix=fix, timeout=timeout, on_tick=on_tick), log_dir)


def kill_active_children(runner: object) -> None:
    """Kill a runner's active children, when the runner supports it.

    Called from cancellation handling outside the SIGINT handler, where
    the active-child lock can be acquired safely.

    Args:
        runner: Runner whose ``kill_active`` (when present) is called.
    """
    kill_active = getattr(runner, "kill_active", None)
    if callable(kill_active):
        kill_active()


_kill_active_children = kill_active_children


def install_sigint_handler(
    runner: object, cancelled: threading.Event
) -> Callable[..., object] | None:
    """Install the shared Ctrl-C handler on the main thread.

    The handler only records cancellation and raises
    ``KeyboardInterrupt``; it never takes the active-child lock, so
    Ctrl-C inside a locked section cannot deadlock. Active children
    are killed by the deferred cancellation handling outside the
    handler. Outside ``run_steps`` (build-bridge's Java probe)
    callers install it too, so no child is orphaned.

    Args:
        runner: Runner whose active children deferred cancellation
            handling kills. The handler itself does not call it.
        cancelled: Event set when Ctrl-C is received.

    Returns:
        The previous handler to restore, or ``None`` when not on the
        main thread (nothing installed).
    """
    bind = getattr(runner, "_bind_cancellation", None)
    if callable(bind):
        bind(cancelled)

    def handler(signum: int, frame: object) -> None:
        """Record cancellation and interrupt, without touching locks.

        Args:
            signum: Signal number received.
            frame: Interrupted stack frame.

        Raises:
            KeyboardInterrupt: Always, after recording cancellation.
        """
        del signum, frame
        cancelled.set()
        raise KeyboardInterrupt

    if threading.current_thread() is not threading.main_thread():
        return None
    return signal.signal(signal.SIGINT, handler)


def restore_sigint_handler(previous: Callable[..., object] | None) -> None:
    """Restore a handler saved by ``install_sigint_handler``.

    Args:
        previous: Handler returned by install, or ``None`` for no-op.
    """
    if previous is not None:
        signal.signal(signal.SIGINT, previous)


def positive_finite_float(value: str) -> float:
    """Parse a ``--timeout`` value as a positive finite float.

    Args:
        value: Raw command-line text.

    Returns:
        The parsed timeout in seconds.

    Raises:
        argparse.ArgumentTypeError: If the value is not a positive
            finite number (including ``nan`` and ``inf``).
    """
    try:
        parsed = float(value)
    except ValueError as error:
        raise argparse.ArgumentTypeError(f"invalid timeout value: {value!r}") from error
    if not math.isfinite(parsed) or parsed <= 0:
        raise argparse.ArgumentTypeError("--timeout must be a positive finite number of seconds")
    return parsed


def run_steps(
    steps: list[Step],
    runner: Runner,
    reporter: Reporter,
    *,
    keep_going: bool = False,
    timeout: float | None = None,
    log_dir: Path | None = None,
    fix: bool = False,
    emit_summary: bool = True,
    index_offset: int = 0,
    jobs: int = 1,
    before: tuple[str, str] | None = None,
    total_override: int | None = None,
) -> tuple[list[StepResult], int]:
    """Run steps and report each outcome.

    Stop-on-first-failure unless ``keep_going``. ``jobs > 1`` runs
    per-scope lanes (serial in-lane, events replayed in step order);
    ``before=(a, b)`` makes lane ``b`` wait for lane ``a``. Ctrl-C
    kills active groups, cancels the current step, skips the rest,
    prints the summary, and returns 130 (cooperative in lanes).

    Args:
        steps: Steps to run, in run order.
        runner: Runner that executes steps.
        reporter: Reporter that receives run events.
        keep_going: Continue after a failure instead of stopping.
        timeout: Per-step timeout in seconds, or ``None``.
        log_dir: Directory for per-step log files, or ``None``.
        fix: Run fix commands where a step defines one.
        emit_summary: Emit the reporter summary for this run.
        index_offset: Steps already run before this batch.
        jobs: Maximum parallel lanes when greater than one.
        before: Scope pair where the second waits for the first.
        total_override: Total across batches, for partial runs.

    Returns:
        Step results in step order and the clamped process exit
        code (130 when Ctrl-C cancelled the run).
    """
    started = time.monotonic()
    begin = getattr(reporter, "begin", None)
    if callable(begin):
        begin(steps)
    tick = getattr(reporter, "tick", None)
    on_tick = tick if (jobs <= 1 and callable(tick)) else None
    total = total_override if total_override is not None else index_offset + len(steps)
    cancelled = threading.Event()
    previous = install_sigint_handler(runner, cancelled)
    results: list[StepResult] = []
    try:
        if jobs and jobs > 1 and len(steps) > 1:
            filled: list[StepResult | None] = [None] * len(steps)
            try:
                _run_steps_parallel(
                    steps,
                    runner,
                    keep_going=keep_going,
                    timeout=timeout,
                    log_dir=log_dir,
                    fix=fix,
                    jobs=jobs,
                    before=before,
                    cancelled=cancelled,
                    filled=filled,
                )
            except KeyboardInterrupt:
                # Killed lanes recorded what they could before re-raise.
                pass
            results = [
                result
                if result is not None
                else StepResult(
                    step=step,
                    status="skip",
                    exit_code=None,
                    seconds=0.0,
                    skip_reason="interrupted",
                )
                for result, step in zip(filled, steps, strict=True)
            ]
            for position, result in enumerate(results):
                reporter.step_start(result.step, index_offset + position + 1, total)
                reporter.step_end(result)
        else:
            stopped = False
            current: Step | None = None
            try:
                for position, step in enumerate(steps):
                    current = step
                    reporter.step_start(step, index_offset + position + 1, total)
                    if stopped:
                        result = StepResult(
                            step=step,
                            status="skip",
                            exit_code=None,
                            seconds=0.0,
                            skip_reason="stopped after first failure",
                        )
                    else:
                        result = _run_one(
                            step,
                            runner,
                            fix=fix,
                            timeout=timeout,
                            log_dir=log_dir,
                            on_tick=on_tick,
                        )
                    results.append(result)
                    reporter.step_end(result)
                    current = None
                    if result.status in ("fail", "env", "timeout") and not keep_going:
                        stopped = True
            except KeyboardInterrupt:
                kill_active_children(runner)
                if current is not None:
                    cancelled_result = StepResult(
                        step=current,
                        status="cancelled",
                        exit_code=None,
                        seconds=0.0,
                        output="interrupted",
                    )
                    results.append(cancelled_result)
                    reporter.step_end(cancelled_result)
                    start = steps.index(current) + 1
                else:
                    start = len(results)
                for step in steps[start:]:
                    skipped = StepResult(
                        step=step,
                        status="skip",
                        exit_code=None,
                        seconds=0.0,
                        skip_reason="interrupted",
                    )
                    reporter.step_start(step, index_offset + steps.index(step) + 1, total)
                    results.append(skipped)
                    reporter.step_end(skipped)
    finally:
        restore_sigint_handler(previous)
    code = EXIT_INTERRUPTED if cancelled.is_set() else process_exit_code(results)
    if emit_summary:
        reporter.summary(results, time.monotonic() - started)
    return results, code


def _run_steps_parallel(
    steps: list[Step],
    runner: Runner,
    *,
    keep_going: bool,
    timeout: float | None,
    log_dir: Path | None,
    fix: bool,
    jobs: int,
    before: tuple[str, str] | None,
    cancelled: threading.Event,
    filled: list[StepResult | None],
) -> None:
    """Run steps in per-scope lanes, filling ``filled`` by position.

    Args:
        steps: Steps to run, grouped by scope prefix into lanes.
        runner: Runner that executes steps.
        keep_going: Continue other lanes after a failure.
        timeout: Per-step timeout in seconds, or ``None``.
        log_dir: Log directory, or ``None``.
        fix: Run fix commands where defined.
        jobs: Maximum lanes to run at once.
        before: Scope pair where the second waits for the first.
        cancelled: Set by the Ctrl-C handler; lanes then skip the
            rest instead of starting new steps.
        filled: Shared results list indexed by step position.
    """
    lanes: dict[str, list[tuple[int, Step]]] = {}
    for position, step in enumerate(steps):
        scope = step.id.split(":", 1)[0]
        lanes.setdefault(scope, []).append((position, step))
    results = filled
    stop = threading.Event()
    first_done = threading.Event()
    before_pair = before if before and before[0] in lanes and before[1] in lanes else None
    if before_pair is None:
        first_done.set()

    def run_lane(scope: str, lane_steps: list[tuple[int, Step]]) -> None:
        """Run one lane serially, honoring the before edge and stop.

        Args:
            scope: Lane scope name.
            lane_steps: Positioned steps for the lane.
        """
        if before_pair is not None and scope == before_pair[1]:
            first_done.wait()
        try:
            for position, step in lane_steps:
                if cancelled.is_set() or stop.is_set():
                    result = StepResult(
                        step=step,
                        status="skip",
                        exit_code=None,
                        seconds=0.0,
                        skip_reason=(
                            "interrupted" if cancelled.is_set() else "stopped after first failure"
                        ),
                    )
                else:
                    result = _run_one(step, runner, fix=fix, timeout=timeout, log_dir=log_dir)
                    if cancelled.is_set() and result.status != "skip":
                        result = replace(result, status="cancelled", exit_code=None)
                results[position] = result
                if result.status in ("fail", "env", "timeout") and not keep_going:
                    stop.set()
        finally:
            if before_pair is not None and scope == before_pair[0]:
                first_done.set()

    with ThreadPoolExecutor(max_workers=min(jobs, len(lanes))) as pool:
        try:
            futures = [pool.submit(run_lane, scope, lane) for scope, lane in lanes.items()]
            for future in futures:
                future.result()
        except KeyboardInterrupt:
            kill_active_children(runner)
            raise


def default_log_dir(root: Path) -> Path:
    """Return the default per-step log directory for a checkout.

    Args:
        root: Repository root directory.

    Returns:
        The ``target/zxcp-check`` directory under the root.
    """
    return root / "target" / "zxcp-check"


def tool_for_step(step: Step) -> str | None:
    """Return the external tool a step needs, when it has a single one.

    Args:
        step: Step to inspect.

    Returns:
        ``cargo``/``uv``, or ``None`` if preflight need not check it.
    """
    if step.id.startswith("rust:"):
        return "cargo"
    if step.id.startswith("python:ruff"):
        return "uv"
    return None


@dataclass(frozen=True)
class MissingTool:
    """A required tool that preflight did not find.

    Attributes:
        name: Tool that is missing.
        step_ids: Steps that need the tool.
        hint: How to run the selection without the missing tool.
    """

    name: str
    step_ids: tuple[str, ...]
    hint: str


def _skip_hint(steps: list[Step], excluded_ids: tuple[str, ...]) -> str:
    """Build the ``--only`` combination that avoids a missing tool.

    Args:
        steps: Selected steps in run order.
        excluded_ids: Ids of the steps that need the missing tool.

    Returns:
        Hint naming the retained step ids that do not need the tool.
    """
    excluded = set(excluded_ids)
    kept = [step for step in steps if _nonrun_result(step) is None and step.id not in excluded]
    if not kept:
        return "no selected scope avoids it"
    # Name the exact retained steps: bare scope shorthand would expand
    # to steps outside this selection that may need the missing tool.
    ids = ",".join(step.id for step in kept)
    return f"run with --only {ids} to skip it"


def java_home_from_env() -> str | None:
    """Return ``JAVA_HOME`` read the way the platform wrapper reads it.

    Returns:
        The value with every quote removed on Windows, matching
        ``gradlew.bat``; the literal value elsewhere, matching
        ``gradlew``. ``None`` when ``JAVA_HOME`` is unset, or empty on
        POSIX where ``gradlew`` falls back to ``PATH``; a set value
        that normalizes to empty on Windows returns ``""`` instead,
        since ``gradlew.bat`` treats it as authoritative and invalid.
    """
    if "JAVA_HOME" not in os.environ:
        return None
    raw = os.environ["JAVA_HOME"]
    if is_windows():
        return raw.replace('"', "")
    return raw or None


def _java_available(lookup: Callable[[str], str | None]) -> bool:
    """Return whether the Java executable the JVM gate will run exists.

    A set ``JAVA_HOME`` selects ``bin/java`` (``java.exe`` on Windows),
    which must exist and be executable, matching the Gradle wrapper;
    there is no fallback to ``PATH`` in that case, including a value
    set but empty after normalization on Windows. Without a usable
    ``JAVA_HOME`` value, ``java`` is resolved through ``PATH``.

    Args:
        lookup: Tool lookup callable like ``shutil.which``.

    Returns:
        True when a usable Java executable was found.
    """
    java_home = java_home_from_env()
    if java_home is None:
        return lookup("java") is not None
    if not java_home:
        return False
    exe_name = "java.exe" if is_windows() else "java"
    executable = Path(java_home) / "bin" / exe_name
    return executable.is_file() and (is_windows() or os.access(executable, os.X_OK))


def preflight(
    steps: list[Step],
    which: object = None,
) -> list[MissingTool]:
    """Check that the tools the selected steps need are present.

    JVM also needs its wrapper file and Java; workflow resolves itself.

    Args:
        steps: Selected steps in run order.
        which: Tool lookup callable like ``shutil.which``. Defaults
            to ``shutil.which``.

    Returns:
        One entry per missing tool, in first-needed order.
    """
    lookup = which if callable(which) else shutil.which
    missing: dict[str, list[str]] = {}
    order: list[str] = []
    for step in steps:
        if _nonrun_result(step) is not None:
            continue
        needed = tool_for_step(step)
        java_missing = False
        if step.id == "jvm:gradle":
            wrapper = gradle_wrapper_path(step.cwd)
            if not wrapper.is_file():
                needed = str(wrapper)
            elif not _java_available(lookup):
                needed = "java"
                java_missing = True
        if not java_missing and (needed is None or lookup(needed) is not None):
            continue
        if needed not in missing:
            missing[needed] = []
            order.append(needed)
        missing[needed].append(step.id)
    return [
        MissingTool(
            name=name,
            step_ids=tuple(missing[name]),
            hint=_skip_hint(steps, tuple(missing[name])),
        )
        for name in order
    ]


def git_text(root: Path, args: list[str]) -> str | None:
    """Run a git command and return its decoded stdout.

    Surrogateescape: non-UTF-8 paths survive; callers test only
    ASCII prefixes/suffixes, so escapes are harmless.

    Args:
        root: Repository root directory.
        args: Arguments after ``git``.

    Returns:
        Stdout on success, or ``None`` when git is unavailable or
        the command fails.
    """
    try:
        result = subprocess.run(
            ["git", *args],
            cwd=root,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="surrogateescape",
            check=False,
        )
    except OSError:
        return None
    if result.returncode != 0:
        return None
    return result.stdout


def git_lines(root: Path, args: list[str]) -> list[str] | None:
    """Run a git command and return its output lines.

    Args:
        root: Repository root directory.
        args: Arguments after ``git``.

    Returns:
        Output lines on success, or ``None`` when git is unavailable or
        the command fails.
    """
    text = git_text(root, args)
    if text is None:
        return None
    return [line.strip() for line in text.splitlines() if line.strip()]


def git_paths(root: Path, args: list[str]) -> list[str] | None:
    """Run a git command that lists paths and return the raw paths.

    Callers pass ``-z`` (NUL-terminated, unquoted); entries are
    returned raw, so names with spaces survive intact.

    Args:
        root: Repository root directory.
        args: Arguments after ``git``, including ``-z``.

    Returns:
        Paths on success, or ``None`` when git is unavailable or
        the command fails.
    """
    text = git_text(root, args)
    if text is None:
        return None
    return [path for path in text.split("\0") if path]


class PrettyReporter:
    """Grouped scope headings, one symbol line per step, verdict.

    On a TTY the runner drives a braille spinner on the live line
    (poll slices call ``tick``; no thread): glyph + full step id,
    redrawn in place, replaced by the final symbol line at step
    end. Cursor hidden refcounted for the live line's lifetime.
    """

    def __init__(
        self,
        out: TextIO | None = None,
        err: TextIO | None = None,
        *,
        color: bool = False,
        environ: Mapping[str, str] | None = None,
        live: bool | None = None,
    ) -> None:
        """Create a reporter.

        Args:
            out: Stream for step lines. Defaults to stdout.
            err: Stream for failure detail. Defaults to stderr.
            color: Emit ANSI colors when True.
            environ: Environment mapping for live-line gating.
            live: Force live lines on/off; defaults to TTY detection
                (verbose streaming passes False).
        """
        self._out = _SafeTextStream(out if out is not None else sys.stdout)
        self._err = _SafeTextStream(err if err is not None else sys.stderr)
        self._plain = PlainReporter(out=self._out, err=self._err)
        self._color = color
        if environ is None:
            environ = os.environ
        isatty = getattr(self._out, "isatty", None)
        tty_live = (bool(isatty()) if callable(isatty) else False) and "NO_COLOR" not in environ
        self._live = tty_live if live is None else (live and tty_live)
        self._ok_symbol, self._fail_symbol, self._skip_symbol = symbols_for(out)
        self._scope: str | None = None
        self._live_active = False
        self._cursor_depth = 0
        self._frame_index = 0
        self._name_width = 0

    def begin(self, steps: list[Step]) -> None:
        """Compute the common step-name width for this run.

        Args:
            steps: All steps in the run, in run order.
        """
        self._name_width = step_name_width(steps)

    def tick(self) -> None:
        """Redraw the spinner glyph on the live line."""
        if not self._live_active:
            return
        self._frame_index += 1
        frame = SPINNER_FRAMES[self._frame_index % len(SPINNER_FRAMES)]
        print(f"\r{frame}", end="", file=self._out, flush=True)

    def _paint(self, code: str, text: str) -> str:
        """Wrap text in an ANSI color when color is enabled.

        Args:
            code: ANSI escape code without the trailing ``m``.
            text: Text to wrap.

        Returns:
            The painted text, or the plain text when color is off.
        """
        if not self._color:
            return text
        return f"\033[{code}m{text}\033[0m"

    def _acquire_cursor(self) -> None:
        """Hide the cursor when the first live line appears."""
        self._cursor_depth += 1
        if self._cursor_depth == 1:
            print("\x1b[?25l", end="", file=self._out, flush=True)

    def _release_cursor(self) -> None:
        """Show the cursor when the last live line finishes."""
        if self._cursor_depth == 0:
            return
        self._cursor_depth -= 1
        if self._cursor_depth == 0:
            print("\x1b[?25h", end="", file=self._out, flush=True)

    def _symbol(self, result: StepResult) -> str:
        """Return the painted status symbol for a result.

        Args:
            result: The step result.

        Returns:
            Painted pass/fail/skip symbol (ASCII fallback streams).
        """
        if result.status == "pass":
            return self._paint(COLOR_GREEN, self._ok_symbol)
        if result.status == "skip":
            return self._paint(COLOR_DIM, self._skip_symbol)
        return self._paint(COLOR_RED, self._fail_symbol)

    def step_start(self, step: Step, index: int, total: int) -> None:
        """Print the scope heading and, on a live TTY, the spinner line.

        Args:
            step: Step that is starting.
            index: 1-based position of the step in the run.
            total: Total number of steps in the run.
        """
        del index, total
        scope = step.id.split(":", 1)[0]
        if scope != self._scope:
            self._scope = scope
            heading = scope_heading(scope, icons=self._live, stream=self._out)
            print(self._paint(COLOR_BOLD, heading), file=self._out, flush=True)
        if self._live:
            self._acquire_cursor()
            self._live_active = True
            self._frame_index = 0
            print(
                live_line(SPINNER_FRAMES[0], step.id),
                end="",
                file=self._out,
                flush=True,
            )

    def step_end(self, result: StepResult) -> None:
        """Replace the live line with the final step line.

        Args:
            result: The step result.
        """
        short = _short_name(result.step.id)
        width = self._name_width or len(short)
        symbol = self._symbol(result)
        if result.status == "skip":
            word = "skipped"
            if result.skip_reason:
                word += f" ({result.skip_reason})"
            line = f"  {symbol} {short:<{width}} {self._paint(COLOR_DIM, word)}"
        else:
            padded = f"{format_duration(result.seconds):>6}"
            line = f"  {symbol} {short:<{width}} {self._paint(COLOR_DIM, padded)}"
        if self._live_active:
            print(f"\r{line}", file=self._out, flush=True)
            self._live_active = False
            self._release_cursor()
        else:
            print(line, file=self._out, flush=True)
        if result.status not in ("pass", "skip"):
            for detail in failure_lines(result):
                print(self._paint("31", detail), file=self._err, flush=True)

    def note(self, text: str) -> None:
        """Print a muted note line.

        Args:
            text: Note text to show.
        """
        print(self._paint("2", text), file=self._out, flush=True)

    def fixed_files(self, files: list[str]) -> None:
        """Print one line per fixed file.

        Args:
            files: Repository-relative paths this run fixed.
        """
        self._plain.fixed_files(files)

    def summary(self, results: list[StepResult], seconds: float) -> None:
        """Print the shared verdict line (no table).

        Args:
            results: All step results in run order.
            seconds: Total wall-clock duration of the run.
        """
        self._release_cursor()
        symbols = (self._ok_symbol, self._fail_symbol, self._skip_symbol)
        print(
            verdict_text(results, seconds, symbols=symbols, paint=self._paint),
            file=self._out,
            flush=True,
        )


def _event_for(result: StepResult) -> dict[str, object]:
    """Build the JSON event fields for a finished step.

    Args:
        result: The step result.

    Returns:
        Event fields shared by the json reporter.
    """
    event: dict[str, object] = {
        "event": "end",
        "id": result.step.id,
        "status": result.status,
        "exit": result.exit_code,
        "seconds": round(result.seconds, 3),
        "log": str(result.log) if result.log is not None else None,
        "rerun": result.step.rerun,
        "reason": result.skip_reason or None,
    }
    if result.diagnostics:
        event["diagnostics"] = list(result.diagnostics)
        event["diagnostics_truncated"] = result.diagnostics_truncated
    return event


class JsonReporter:
    """Reporter that writes JSON Lines to stdout, human text to stderr."""

    def __init__(self, out: TextIO | None = None, err: TextIO | None = None) -> None:
        """Create a reporter.

        Args:
            out: Stream for JSON events. Defaults to stdout.
            err: Stream for human-readable lines. Defaults to stderr.
        """
        self._out = _SafeTextStream(out if out is not None else sys.stdout)
        self._err = _SafeTextStream(err if err is not None else sys.stderr)
        self._plain = PlainReporter(out=self._err, err=self._err)

    def _emit(self, event: dict[str, object]) -> None:
        """Write one JSON event line.

        Args:
            event: Event fields to serialize.
        """
        print(json.dumps(event), file=self._out, flush=True)

    def step_start(self, step: Step, index: int, total: int) -> None:
        """Emit the step-start event.

        Args:
            step: Step that is starting.
            index: 1-based position of the step in the run.
            total: Total number of steps in the run.
        """
        self._emit({"event": "start", "id": step.id, "index": index, "total": total})

    def step_end(self, result: StepResult) -> None:
        """Emit the step-end event and a human line on stderr.

        Args:
            result: The step result.
        """
        self._emit(_event_for(result))
        self._plain.step_end(result)

    def note(self, text: str) -> None:
        """Print a note as human text on stderr.

        Args:
            text: Note text to show.
        """
        print(text, file=self._err, flush=True)

    def fixed_files(self, files: list[str]) -> None:
        """Emit one fixed-files event and human lines on stderr.

        Args:
            files: Repository-relative paths this run fixed.
        """
        self._emit({"event": "fixed", "files": list(files)})
        self._plain.fixed_files(files)

    def summary(self, results: list[StepResult], seconds: float) -> None:
        """Emit the summary event and a human line on stderr.

        Args:
            results: All step results in run order.
            seconds: Total wall-clock duration of the run.
        """
        self._emit(
            {
                "event": "summary",
                "status": "pass" if process_exit_code(results) == EXIT_OK else "fail",
                "exit": process_exit_code(results),
                "seconds": round(seconds, 3),
                "counts": _status_counts(results),
            }
        )
        self._plain.summary(results, seconds)


class GithubReporter:
    """Reporter using GitHub Actions groups, errors, and step summary."""

    def __init__(
        self,
        out: TextIO | None = None,
        err: TextIO | None = None,
        *,
        step_summary_path: Path | None = None,
        title: str = "check.py",
    ) -> None:
        """Create a reporter.

        Args:
            out: Stream for group and error lines. Defaults to stdout.
            err: Stream for notes. Defaults to stderr.
            step_summary_path: Path of ``GITHUB_STEP_SUMMARY`` or ``None``.
            title: Script name shown in the summary heading.
        """
        self._out = _SafeTextStream(out if out is not None else sys.stdout)
        self._err = _SafeTextStream(err if err is not None else sys.stderr)
        self._plain = PlainReporter(out=self._out, err=self._err)
        self._step_summary_path = step_summary_path
        self._title = title

    def step_start(self, step: Step, index: int, total: int) -> None:
        """Open a workflow group for the step.

        Args:
            step: Step that is starting.
            index: 1-based position of the step in the run.
            total: Total number of steps in the run.
        """
        print(f"::group::{step.id} [{index}/{total}]", file=self._out, flush=True)

    def step_end(self, result: StepResult) -> None:
        """Close the group and emit an error annotation on failure.

        Args:
            result: The step result.
        """
        if result.status not in ("pass", "skip"):
            for line in failure_lines(result):
                print(line, file=self._out, flush=True)
            exit_text = str(result.exit_code) if result.exit_code is not None else result.status
            print(
                f"::error::{result.step.id} failed (exit {exit_text}, {result.seconds:.2f}s)",
                file=self._out,
                flush=True,
            )
        if result.skip_reason:
            print(f"::notice::{result.skip_reason}", file=self._out, flush=True)
        print("::endgroup::", file=self._out, flush=True)

    def note(self, text: str) -> None:
        """Print a note line to stderr.

        Args:
            text: Note text to show.
        """
        print(text, file=self._err, flush=True)

    def fixed_files(self, files: list[str]) -> None:
        """Print one line per fixed file.

        Args:
            files: Repository-relative paths this run fixed.
        """
        self._plain.fixed_files(files)

    def summary(self, results: list[StepResult], seconds: float) -> None:
        """Append a markdown summary table and print the verdict.

        Args:
            results: All step results in run order.
            seconds: Total wall-clock duration of the run.
        """
        counts = _status_counts(results)
        verdict = "all green" if process_exit_code(results) == EXIT_OK else "FAILED"
        lines = [
            f"### {self._title}: {verdict} in {seconds:.2f}s",
            "",
            "| step | status | seconds | exit |",
            "|---|---|---:|---:|",
        ]
        for result in results:
            exit_text = "" if result.exit_code is None else str(result.exit_code)
            lines.append(
                f"| {result.step.id} | {_status_word(result)} "
                f"| {result.seconds:.2f} | {exit_text} |"
            )
        lines.append(
            f"\n{counts['pass']} passed, {counts['skip']} skipped, "
            f"{_failed_count(counts)} failed "
            f"in {seconds:.2f}s"
        )
        text = "\n".join(lines) + "\n"
        if self._step_summary_path is not None:
            try:
                with self._step_summary_path.open(
                    "a", encoding="utf-8", errors="surrogateescape"
                ) as handle:
                    handle.write(text)
            except OSError as error:
                print(
                    f"warning: cannot append step summary: {error}",
                    file=self._err,
                    flush=True,
                )
        print(text, file=self._out, flush=True)


def steps_payload(steps: list[Step], reason_for: Callable[[Step], str]) -> dict[str, object]:
    """Build the ``--list`` JSON payload for a step list.

    Args:
        steps: Steps to describe, in run order.
        reason_for: Callable returning the reason string for a step.

    Returns:
        Mapping with a ``steps`` list of step descriptions.
    """
    return {
        "steps": [
            {
                "id": step.id,
                "scope": step.id.split(":", 1)[0],
                "cmd": list(step.cmd),
                "cwd": str(step.cwd),
                "reason": reason_for(step),
            }
            for step in steps
        ]
    }


def format_step_lines(steps: list[Step], reason_for: Callable[[Step], str]) -> list[str]:
    """Format steps as human ``--list`` lines.

    Args:
        steps: Steps to describe, in run order.
        reason_for: Callable returning the reason string for a step.

    Returns:
        One display line per step.
    """
    return [f"{step.id}: {' '.join(step.cmd)} ({reason_for(step)})" for step in steps]


def make_reporter(
    fmt: str,
    *,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    environ: Mapping[str, str] | None = None,
    title: str = "check.py",
    live: bool | None = None,
) -> Reporter:
    """Build the reporter for a resolved format name.

    Args:
        fmt: One of ``pretty``, ``plain``, ``json``, or ``github``.
        stdout: Primary stream for the reporter.
        stderr: Secondary stream for human text in json mode.
        environ: Environment mapping for reporter settings.
        title: Script name for the github summary heading.
        live: Force pretty live lines on/off (verbose passes False).

    Returns:
        The reporter for the format.

    Raises:
        ValueError: If the format name is unknown.
    """
    if environ is None:
        environ = os.environ
    if fmt == "plain":
        return PlainReporter(out=stdout, err=stderr)
    if fmt == "pretty":
        return PrettyReporter(
            out=stdout,
            err=stderr,
            color=color_enabled(environ, stdout or sys.stdout),
            environ=environ,
            live=live,
        )
    if fmt == "json":
        return JsonReporter(out=stdout, err=stderr)
    if fmt == "github":
        summary_value = environ.get("GITHUB_STEP_SUMMARY", "")
        return GithubReporter(
            out=stdout,
            err=stderr,
            step_summary_path=Path(summary_value) if summary_value else None,
            title=title,
        )
    raise ValueError(f"unknown format: {fmt}")
