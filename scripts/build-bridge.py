# SPDX-License-Identifier: GPL-3.0-or-later

"""Build the bridge JAR from the Kotlin project.

The script checks for a Java version at or above the required major
version, then runs the Gradle wrapper task that produces
``bridge-jvm/build/libs/bridge.jar``. It uses only the standard
library plus the sibling ``zxcp_ci`` module, and works on Linux,
macOS, and Windows.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import threading
import time
from dataclasses import replace
from pathlib import Path

import zxcp_ci
from zxcp_ci import Step

MIN_JAVA_MAJOR = 21
BRIDGE_JAR_TASK = "bridgeJar"

_VERSION_PATTERN = re.compile(r'version\s+"([^"]+)"')
_VERSIONED_JAVA_HOME_PATTERN = re.compile(r"^JAVA_HOME_(\d+)_(?i:X64|X86|ARM64|ARM)$")
_JAVA_OS_ARCH_PATTERN = re.compile(r"^\s*os\.arch\s*=\s*(\S+)\s*$", re.MULTILINE)
_JAVA_PROBE_STEP_ID = "bridge:java-probe"
_JAVA_PROBE_TIMEOUT_SECONDS = 10
_RUNNER_ARCH_JDK_ARCHES = {
    "X64": frozenset({"amd64", "x86_64"}),
    "ARM64": frozenset({"aarch64", "arm64"}),
    "X86": frozenset({"x86", "i386", "i486", "i586", "i686"}),
    "ARM": frozenset({"arm"}),
}


class BuildBridgeError(Exception):
    """Raised when a build prerequisite is missing or unusable."""


class _DeferredStepEndReporter:
    """Hold step-end events until the caller validates the result.

    Every other reporter call delegates to the wrapped reporter.
    """

    def __init__(self, inner: zxcp_ci.Reporter) -> None:
        """Wrap ``inner``, holding its step-end events.

        Args:
            inner: Reporter receiving the held events once emitted.
        """
        self._inner = inner
        self.deferred: zxcp_ci.StepResult | None = None

    def __getattr__(self, name: str) -> object:
        """Delegate reporter calls other than ``step_end`` to the inner reporter.

        Args:
            name: Attribute requested on the wrapped reporter.

        Returns:
            The inner reporter's attribute.
        """
        return getattr(self._inner, name)

    def step_end(self, result: zxcp_ci.StepResult) -> None:
        """Hold a step-end event instead of emitting it.

        Args:
            result: The step result to emit later.
        """
        self.deferred = result

    def emit_deferred(self, result: zxcp_ci.StepResult | None = None) -> None:
        """Emit the held step end, or a replacement result when given.

        Args:
            result: Replacement result to emit instead of the held one.
        """
        held = result if result is not None else self.deferred
        self.deferred = None
        if held is not None:
            self._inner.step_end(held)


def parse_java_major(output: str) -> int | None:
    """Parse the major version from Java version output.

    Args:
        output: Text printed by ``java -version``.

    Returns:
        The major version, or ``None`` when no version is present. Legacy
        ``1.x`` versions report ``x`` as the major version.
    """
    match = _VERSION_PATTERN.search(output)
    if match is None:
        return None
    parts = match.group(1).split(".")

    def major_part(token: str) -> int:
        """Parse one dotted version token.

        Args:
            token: One component of the version string.

        Returns:
            The integer prefix of the token.

        Raises:
            ValueError: If the token has no integer prefix.
        """
        return int(token.split("-", 1)[0])

    try:
        first = major_part(parts[0])
        if first == 1 and len(parts) > 1:
            return major_part(parts[1])
        return first
    except ValueError:
        return None


def _java_executable_for_home(java_home: str) -> str:
    """Return the Java executable inside a JDK home.

    Args:
        java_home: JDK home directory.

    Returns:
        Path to the ``java`` executable in that home.
    """
    name = "java.exe" if zxcp_ci.is_windows() else "java"
    return str(Path(java_home) / "bin" / name)


def java_executable() -> str:
    """Return the Java executable to check.

    ``JAVA_HOME`` takes precedence when it is set, otherwise the bare
    ``java`` name is resolved through ``PATH``.

    Returns:
        Path to the Java executable, or ``"java"`` for PATH lookup.
    """
    java_home = os.environ.get("JAVA_HOME", "").strip()
    if java_home:
        return _java_executable_for_home(java_home)
    return "java"


def _probe_java(executable: str, runner: zxcp_ci.Runner) -> tuple[int, str | None] | None:
    """Probe a Java executable for its major version and architecture.

    The probe runs as a step through ``runner``, so it is tracked and
    killed as a process group on Ctrl-C or timeout like any other child.
    The properties switch makes the JVM report ``os.arch`` alongside
    the version output.

    Args:
        executable: Java executable to probe.
        runner: Runner that executes and tracks the probe.

    Returns:
        ``(major, os_arch)``, or ``None`` when the probe times out,
        cannot start, exits non-zero, or has no parseable version.
        ``os_arch`` is ``None`` when the property is absent.
    """
    step = Step(
        id=_JAVA_PROBE_STEP_ID,
        cmd=(executable, "-XshowSettings:properties", "-version"),
        cwd=Path.cwd(),
    )
    result = runner.run(step, timeout=_JAVA_PROBE_TIMEOUT_SECONDS)
    if result.status != "pass":
        return None
    output = result.output or ""
    major = parse_java_major(output)
    if major is None:
        return None
    arch_match = _JAVA_OS_ARCH_PATTERN.search(output)
    java_arch = arch_match.group(1).lower() if arch_match else None
    return major, java_arch


def _runner_arch() -> str | None:
    """Return the recognized GitHub runner architecture.

    Returns:
        Normalized ``RUNNER_ARCH`` such as ``X64`` or ``ARM64``, or
        ``None`` when the variable is unset or unrecognized.
    """
    value = os.environ.get("RUNNER_ARCH", "").strip().upper()
    if value in _RUNNER_ARCH_JDK_ARCHES:
        return value
    return None


def _java_arch_matches(runner_arch: str, java_arch: str | None) -> bool:
    """Return whether a probed JVM architecture matches the runner.

    Args:
        runner_arch: Normalized runner architecture.
        java_arch: Lowercased ``os.arch`` reported by the JVM, when known.

    Returns:
        True when the JVM architecture is compatible with the runner.
    """
    return java_arch is not None and java_arch in _RUNNER_ARCH_JDK_ARCHES[runner_arch]


def _normalized_home(home: str) -> str:
    """Return a comparison key for a JDK home path.

    Args:
        home: JDK home path taken from an environment variable.

    Returns:
        Absolute, case-normalized path text used only to recognize
        the same home reached through different variables.
    """
    return os.path.normcase(os.path.abspath(home))


def _select_java_home(runner: zxcp_ci.Runner) -> str | None:
    """Pick a fallback JDK home when the current Java is unusable.

    Only versioned variables with a known architecture suffix, such as
    ``JAVA_HOME_21_X64`` or the lowercase macOS ``JAVA_HOME_21_arm64``,
    are considered. The suffix does not decide architecture: every
    candidate is probed and must report a compatible ``os.arch`` when
    ``RUNNER_ARCH`` is recognized. Identical homes are probed once and
    the current ``JAVA_HOME`` is never probed twice. The current Java is
    probed only when a fallback candidate exists, so the check is
    unchanged otherwise.

    Args:
        runner: Runner that executes the probes under its lifecycle.

    Returns:
        The home of the suitable versioned JDK with the highest
        verified major version, or ``None`` to keep the current
        ``JAVA_HOME`` or ``PATH`` Java.
    """
    java_home = os.environ.get("JAVA_HOME", "").strip()
    current_key = _normalized_home(java_home) if java_home else None
    candidates: dict[str, tuple[int, str, str]] = {}
    for name, value in os.environ.items():
        match = _VERSIONED_JAVA_HOME_PATTERN.match(name)
        if match is None:
            continue
        declared = int(match.group(1))
        raw = value.strip()
        home = os.path.abspath(raw) if raw else ""
        if declared < MIN_JAVA_MAJOR or not home:
            continue
        key = _normalized_home(home)
        if key == current_key:
            continue
        previous = candidates.get(key)
        if previous is None or (declared, name) > (previous[0], previous[1]):
            candidates[key] = (declared, name, home)
    if not candidates:
        return None
    runner_arch = _runner_arch()
    current = _java_executable_for_home(java_home) if java_home else "java"
    current_probe = _probe_java(current, runner)
    if current_probe is not None:
        current_major, current_arch = current_probe
        if current_major >= MIN_JAVA_MAJOR and (
            runner_arch is None or _java_arch_matches(runner_arch, current_arch)
        ):
            return None
    suitable: list[tuple[int, int, str, str]] = []
    ordered = sorted(candidates.values(), key=lambda candidate: candidate[:2], reverse=True)
    for declared, name, home in ordered:
        probed = _probe_java(_java_executable_for_home(home), runner)
        if probed is None:
            continue
        major, java_arch = probed
        if major < MIN_JAVA_MAJOR:
            continue
        if runner_arch is not None and not _java_arch_matches(runner_arch, java_arch):
            continue
        suitable.append((major, declared, name, home))
    if not suitable:
        return None
    return max(suitable, key=lambda candidate: candidate[:3])[3]


def _classify_java_output(output: str, returncode: int, executable: str) -> int:
    """Classify ``java -version`` output into a major version or an error.

    Args:
        output: Combined stdout/stderr text from ``java -version``.
        returncode: Exit code of the probe.
        executable: Java executable that was probed.

    Returns:
        The Java major version that was found.

    Raises:
        BuildBridgeError: If the probe failed, the version is
            unparseable, or it is older than the required major.
    """
    if returncode != 0:
        raise BuildBridgeError(
            f"Java 21 or newer is required but `{executable} -version` "
            f"failed with exit code {returncode}. Install a JDK 21 "
            f"or newer, then run this script again. Output: {output.strip()}"
        )
    major = parse_java_major(output)
    if major is None:
        detail = output.strip() or f"exit code {returncode}"
        raise BuildBridgeError(
            "Java 21 or newer is required but the Java version could not be "
            f"read from `java -version`. Install a JDK 21 or newer, then run "
            f"this script again. Output: {detail}"
        )
    if major < MIN_JAVA_MAJOR:
        raise BuildBridgeError(
            f"Java {MIN_JAVA_MAJOR} or newer is required but Java {major} was "
            f"found. Install a JDK {MIN_JAVA_MAJOR} or newer, then run this "
            f"script again. Output: {output.strip()}"
        )
    return major


def require_wrapper(project_dir: Path, windows: bool) -> Path:
    """Check that the Gradle wrapper script and JAR are present.

    Args:
        project_dir: Directory that holds the Gradle wrapper.
        windows: Whether to select the Windows wrapper script.

    Returns:
        Path to the wrapper script to run.

    Raises:
        BuildBridgeError: If the wrapper script or the wrapper JAR is
            missing.
    """
    wrapper = zxcp_ci.gradle_wrapper_path(project_dir, windows=windows)
    if not wrapper.is_file():
        raise BuildBridgeError(
            f"Gradle wrapper not found: {wrapper}. Run this script from a "
            "complete checkout that includes the wrapper script."
        )
    wrapper_jar = project_dir / "gradle" / "wrapper" / "gradle-wrapper.jar"
    if not wrapper_jar.is_file():
        raise BuildBridgeError(
            f"Gradle wrapper JAR not found: {wrapper_jar}. Run this script "
            "from a complete checkout that includes the wrapper JAR."
        )
    return wrapper


def bridge_steps(project_dir: Path, windows: bool | None = None) -> list[Step]:
    """Return the steps ``main`` runs, for ``--list`` and execution.

    Args:
        project_dir: Directory that holds the Gradle wrapper.
        windows: Whether to select the Windows wrapper form. Defaults
            to the current platform.

    Returns:
        Java check and Gradle steps in run order.
    """
    if windows is None:
        windows = zxcp_ci.is_windows()
    return [
        Step(
            id="bridge:java-check",
            cmd=(java_executable(), "-version"),
            cwd=project_dir,
            rerun="python3 scripts/build-bridge.py",
        ),
        Step(
            id="bridge:gradle",
            cmd=tuple(
                zxcp_ci.gradle_wrapper_command(project_dir, BRIDGE_JAR_TASK, windows=windows)
            ),
            cwd=project_dir,
            rerun="python3 scripts/build-bridge.py",
            hint="run the Gradle task directly for full output",
        ),
    ]


def run_build(
    project_dir: Path,
    windows: bool | None = None,
    *,
    runner: zxcp_ci.Runner | None = None,
    reporter: zxcp_ci.Reporter | None = None,
    timeout: float | None = None,
    log_dir: Path | None = None,
) -> int:
    """Build the bridge JAR in the given project directory.

    Both steps run through the shared runner and reporter, so JSON
    mode carries start/end/summary events and per-step logs, and the
    success line goes through the reporter instead of raw stdout.
    When a versioned fallback JDK is selected, ``JAVA_HOME`` is set
    to it for both steps and restored afterwards.

    Args:
        project_dir: Directory that holds the Gradle wrapper.
        windows: Whether to select the Windows wrapper form. Defaults
            to the current platform.
        runner: Injected runner for tests. Defaults to a capturing
            subprocess runner.
        reporter: Injected reporter for step events.
        timeout: Per-step timeout in seconds, or ``None``.
        log_dir: Per-step log directory, or ``None`` for no logs.

    Returns:
        Zero on success, 130 when interrupted, and one when the Gradle
        wrapper fails (its real exit code stays in the step result and
        the error line). Environment, timeout, and cancelled failures
        raise ``BuildBridgeError`` instead of returning.

    Raises:
        BuildBridgeError: If a build prerequisite is missing or the JAR
            was not produced.
    """
    started = time.monotonic()
    active_runner = runner or zxcp_ci.SubprocessRunner()
    active_reporter = reporter or zxcp_ci.PlainReporter()
    cancelled = threading.Event()
    previous_handler = zxcp_ci.install_sigint_handler(active_runner, cancelled)
    original_java_home = os.environ.get("JAVA_HOME")
    selected_java_home: str | None = None
    try:
        try:
            selected_java_home = _select_java_home(active_runner)
        except KeyboardInterrupt:
            zxcp_ci.kill_active_children(active_runner)
            steps = bridge_steps(project_dir, windows=windows)
            cancelled_result = zxcp_ci.StepResult(
                step=steps[0],
                status="cancelled",
                exit_code=None,
                seconds=time.monotonic() - started,
                output="interrupted",
            )
            active_reporter.step_start(steps[0], 1, 2)
            active_reporter.step_end(cancelled_result)
            active_reporter.summary([cancelled_result], time.monotonic() - started)
            return zxcp_ci.EXIT_INTERRUPTED
        if selected_java_home is not None:
            # The Gradle wrapper inherits JAVA_HOME from this process.
            os.environ["JAVA_HOME"] = selected_java_home
        steps = bridge_steps(project_dir, windows=windows)
        java_step, gradle_step = steps[0], steps[1]
        executable = java_step.cmd[0]
        active_reporter.step_start(java_step, 1, 2)
        try:
            java_result = active_runner.run(java_step, timeout=timeout)
        except KeyboardInterrupt:
            zxcp_ci.kill_active_children(active_runner)
            cancelled_result = zxcp_ci.StepResult(
                step=java_step,
                status="cancelled",
                exit_code=None,
                seconds=time.monotonic() - started,
                output="interrupted",
            )
            active_reporter.step_end(cancelled_result)
            active_reporter.summary([cancelled_result], time.monotonic() - started)
            return zxcp_ci.EXIT_INTERRUPTED
        finished_java: zxcp_ci.StepResult | None = None
        java_end_emitted = False
        deferred_reporter = _DeferredStepEndReporter(active_reporter)
        try:
            finished_java = zxcp_ci.finish_result(java_result, log_dir)
            validation_error: BuildBridgeError | None = None
            if finished_java.status == "env":
                validation_error = BuildBridgeError(
                    f"Java 21 or newer is required but `{executable}` was not found. "
                    "Install a JDK 21 or newer, set JAVA_HOME to it or put it on "
                    f"PATH, then run this script again. ({finished_java.output.strip()})"
                )
            elif finished_java.status == "timeout":
                validation_error = BuildBridgeError(
                    f"Java version check timed out after {timeout}s"
                )
            else:
                try:
                    _classify_java_output(
                        finished_java.output,
                        finished_java.exit_code if finished_java.exit_code is not None else 1,
                        executable,
                    )
                    require_wrapper(
                        project_dir, zxcp_ci.is_windows() if windows is None else windows
                    )
                except BuildBridgeError as error:
                    validation_error = error
            if validation_error is not None:
                failure_result = (
                    finished_java
                    if finished_java.status in ("env", "timeout")
                    else replace(finished_java, status="env")
                )
                java_end_emitted = True
                active_reporter.step_end(failure_result)
                active_reporter.summary([failure_result], time.monotonic() - started)
                raise validation_error
            java_end_emitted = True
            active_reporter.step_end(finished_java)

            gradle_results, _code = zxcp_ci.run_steps(
                [gradle_step],
                active_runner,
                deferred_reporter,
                timeout=timeout,
                log_dir=log_dir,
                emit_summary=False,
                index_offset=1,
                total_override=2,
            )
        except KeyboardInterrupt:
            zxcp_ci.kill_active_children(active_runner)
            if finished_java is None:
                cancelled_result = zxcp_ci.StepResult(
                    step=java_step,
                    status="cancelled",
                    exit_code=None,
                    seconds=time.monotonic() - started,
                    output="interrupted",
                )
                active_reporter.step_end(cancelled_result)
                active_reporter.summary([cancelled_result], time.monotonic() - started)
                return zxcp_ci.EXIT_INTERRUPTED
            cancelled_result = zxcp_ci.StepResult(
                step=gradle_step,
                status="cancelled",
                exit_code=None,
                seconds=time.monotonic() - started,
                output="interrupted",
            )
            if not java_end_emitted:
                active_reporter.step_end(finished_java)
            active_reporter.step_start(gradle_step, 2, 2)
            active_reporter.step_end(cancelled_result)
            active_reporter.summary([finished_java, cancelled_result], time.monotonic() - started)
            return zxcp_ci.EXIT_INTERRUPTED
        all_results = [finished_java, *gradle_results]
        gradle_result = gradle_results[0]
        if gradle_result.status == "cancelled":
            deferred_reporter.emit_deferred()
            active_reporter.summary(all_results, time.monotonic() - started)
            return zxcp_ci.EXIT_INTERRUPTED
        if gradle_result.status == "timeout":
            deferred_reporter.emit_deferred()
            active_reporter.summary(all_results, time.monotonic() - started)
            raise BuildBridgeError(f"Gradle step timed out after {timeout}s")
        if gradle_result.status == "env":
            deferred_reporter.emit_deferred()
            active_reporter.summary(all_results, time.monotonic() - started)
            raise BuildBridgeError(
                f"cannot run the Gradle wrapper: {gradle_result.output.strip()}"
            )
        returncode = gradle_result.exit_code if gradle_result.exit_code is not None else 1
        if returncode != 0:
            deferred_reporter.emit_deferred()
            active_reporter.summary(all_results, time.monotonic() - started)
            print(f"error: Gradle exited with code {returncode}", file=sys.stderr, flush=True)
            return zxcp_ci.clamp_exit_code(returncode)
        jar = project_dir / "build" / "libs" / "bridge.jar"
        if not jar.is_file():
            failure_result = replace(gradle_result, status="env")
            deferred_reporter.emit_deferred(failure_result)
            active_reporter.summary([finished_java, failure_result], time.monotonic() - started)
            raise BuildBridgeError(f"Gradle finished without producing the expected JAR: {jar}")
        deferred_reporter.emit_deferred()
        active_reporter.note(f"Built {jar}")
        active_reporter.summary(all_results, time.monotonic() - started)
        return 0
    finally:
        if selected_java_home is not None:
            if original_java_home is None:
                os.environ.pop("JAVA_HOME", None)
            else:
                os.environ["JAVA_HOME"] = original_java_home
        zxcp_ci.restore_sigint_handler(previous_handler)


def main(argv: list[str] | None = None) -> int:
    """Build the bridge JAR for this checkout.

    Args:
        argv: Command-line arguments. Defaults to argparse handling.

    Returns:
        Zero on success, one when Gradle fails (its real code is
        shown), two on a usage error, three on an environment failure
        such as a missing Java or wrapper, and 130 when interrupted.
    """
    parser = argparse.ArgumentParser(
        description="Build the bridge JAR from the Kotlin project.",
        formatter_class=zxcp_ci.help_formatter,
        epilog="Exit codes:\n"
        + zxcp_ci.aligned_lines(
            [
                ("0", "pass"),
                ("1", "Gradle failed (real exit code shown)"),
                ("2", "usage error"),
                ("3", "environment failure (missing Java 21+, wrapper, or wrapper JAR)"),
                ("130", "interrupted"),
            ]
        ),
    )
    parser.add_argument(
        "--format",
        choices=("pretty", "plain", "json", "github"),
        default=None,
        help="output format (default: github on CI, pretty on a TTY, else plain)",
    )
    parser.add_argument(
        "-v", "--verbose", action="store_true", help="stream full command output live"
    )
    parser.add_argument("--list", action="store_true", help="list steps and exit")
    parser.add_argument(
        "--timeout",
        type=zxcp_ci.positive_finite_float,
        default=None,
        metavar="SECS",
        help="per-step timeout in seconds (default: none; expiry exits 3)",
    )
    args = parser.parse_args(argv)

    fmt = zxcp_ci.resolve_format(args.format, os.environ, sys.stdout)
    if args.verbose and fmt == "json":
        parser.error("--verbose cannot be combined with --format json")
    root = zxcp_ci.repo_root()
    project = root / "bridge-jvm"
    if args.list:
        steps = bridge_steps(project)
        if fmt == "json":
            print(
                json.dumps(zxcp_ci.steps_payload(steps, lambda _step: "selected")),
                flush=True,
            )
        else:
            for line in zxcp_ci.format_step_lines(steps, lambda _step: "selected"):
                print(line, flush=True)
        return zxcp_ci.EXIT_OK

    active_reporter = zxcp_ci.make_reporter(
        fmt,
        stdout=sys.stdout,
        stderr=sys.stderr,
        environ=os.environ,
        live=not args.verbose,
        title="build-bridge.py",
    )
    try:
        returncode = run_build(
            project,
            runner=zxcp_ci.SubprocessRunner(verbose=args.verbose),
            reporter=active_reporter,
            timeout=args.timeout,
            log_dir=zxcp_ci.default_log_dir(root),
        )
    except BuildBridgeError as error:
        print(f"error: {error}", file=sys.stderr, flush=True)
        return zxcp_ci.EXIT_ENV
    return returncode


if __name__ == "__main__":
    sys.exit(main())
