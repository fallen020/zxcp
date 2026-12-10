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
import subprocess
import sys
import threading
import time
from pathlib import Path

import zxcp_ci
from zxcp_ci import Step

MIN_JAVA_MAJOR = 21
BRIDGE_JAR_TASK = "bridgeJar"

_VERSION_PATTERN = re.compile(r'version\s+"([^"]+)"')


class BuildBridgeError(Exception):
    """Raised when a build prerequisite is missing or unusable."""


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


def java_executable() -> str:
    """Return the Java executable to check.

    ``JAVA_HOME`` takes precedence when it is set, otherwise the bare
    ``java`` name is resolved through ``PATH``.

    Returns:
        Path to the Java executable, or ``"java"`` for PATH lookup.
    """
    java_home = os.environ.get("JAVA_HOME", "").strip()
    if java_home:
        name = "java.exe" if zxcp_ci.is_windows() else "java"
        return str(Path(java_home) / "bin" / name)
    return "java"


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


def check_java_major() -> int:
    """Check that Java 21 or newer is available.

    Returns:
        The Java major version that was found.

    Raises:
        BuildBridgeError: If Java is missing, exits nonzero, reports an
            unparseable version, or is older than the required major version.
    """
    executable = java_executable()
    try:
        result = subprocess.run(
            [executable, "-version"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as error:
        raise BuildBridgeError(
            f"Java 21 or newer is required but `{executable}` was not found. "
            "Install a JDK 21 or newer, set JAVA_HOME to it or put it on "
            "PATH, then run this script again. "
            f"({error})"
        ) from error
    return _classify_java_output(result.stderr or result.stdout, result.returncode, executable)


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
        Zero on success, otherwise the Gradle wrapper's real exit code.

    Raises:
        BuildBridgeError: If a build prerequisite is missing or the JAR
            was not produced.
    """
    started = time.monotonic()
    steps = bridge_steps(project_dir, windows=windows)
    java_step, gradle_step = steps[0], steps[1]
    active_runner = runner or zxcp_ci.SubprocessRunner()
    active_reporter = reporter or zxcp_ci.PlainReporter()
    executable = java_step.cmd[0]

    cancelled = threading.Event()
    previous_handler = zxcp_ci.install_sigint_handler(active_runner, cancelled)
    try:
        active_reporter.step_start(java_step, 1, 2)
        try:
            java_result = active_runner.run(java_step, timeout=timeout)
        except KeyboardInterrupt:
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
        finished_java = zxcp_ci._finish_result(java_result, log_dir)
        active_reporter.step_end(finished_java)
        if finished_java.status == "env":
            raise BuildBridgeError(
                f"Java 21 or newer is required but `{executable}` was not found. "
                "Install a JDK 21 or newer, set JAVA_HOME to it or put it on "
                f"PATH, then run this script again. ({finished_java.output.strip()})"
            )
        if finished_java.status == "timeout":
            raise BuildBridgeError(f"Java version check timed out after {timeout}s")
        _classify_java_output(
            finished_java.output,
            finished_java.exit_code if finished_java.exit_code is not None else 1,
            executable,
        )
        require_wrapper(project_dir, zxcp_ci.is_windows() if windows is None else windows)

        gradle_results, _code = zxcp_ci.run_steps(
            [gradle_step],
            active_runner,
            active_reporter,
            timeout=timeout,
            log_dir=log_dir,
            emit_summary=False,
            index_offset=1,
            total_override=2,
        )
        all_results = [finished_java, *gradle_results]
        gradle_result = gradle_results[0]
        if gradle_result.status == "cancelled":
            active_reporter.summary(all_results, time.monotonic() - started)
            return zxcp_ci.EXIT_INTERRUPTED
        if gradle_result.status == "timeout":
            active_reporter.summary(all_results, time.monotonic() - started)
            raise BuildBridgeError(f"Gradle step timed out after {timeout}s")
        if gradle_result.status == "env":
            active_reporter.summary(all_results, time.monotonic() - started)
            raise BuildBridgeError(
                f"cannot run the Gradle wrapper: {gradle_result.output.strip()}"
            )
        returncode = gradle_result.exit_code if gradle_result.exit_code is not None else 1
        if returncode != 0:
            active_reporter.summary(all_results, time.monotonic() - started)
            return returncode
        jar = project_dir / "build" / "libs" / "bridge.jar"
        if not jar.is_file():
            raise BuildBridgeError(f"Gradle finished without producing the expected JAR: {jar}")
        # Before the verdict: part of the gradle step's completion.
        active_reporter.note(f"Built {jar}")
        active_reporter.summary(all_results, time.monotonic() - started)
        return 0
    finally:
        zxcp_ci.restore_sigint_handler(previous_handler)


def main(argv: list[str] | None = None) -> int:
    """Build the bridge JAR for this checkout.

    Args:
        argv: Command-line arguments. Defaults to argparse handling.

    Returns:
        Zero on success, one when Gradle fails (its real code is
        shown), two on a usage error, and three on an environment
        failure such as a missing Java or wrapper.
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
    if returncode == zxcp_ci.EXIT_INTERRUPTED:
        return zxcp_ci.EXIT_INTERRUPTED
    if returncode != 0:
        print(f"error: Gradle exited with code {returncode}", file=sys.stderr, flush=True)
    return zxcp_ci.clamp_exit_code(returncode)


if __name__ == "__main__":
    sys.exit(main())
