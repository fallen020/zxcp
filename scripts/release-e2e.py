# SPDX-License-Identifier: GPL-3.0-or-later

"""Build the release binary and run binary-level tests against it.

The script builds the bridge JAR when one is missing and builds the
optimized executable with Cargo. It checks for the release binary, runs
smoke commands, and runs the binary-level suite with the release binary selected
through an environment variable. The first failing step stops the run with
a nonzero exit code. The live network test runs only with ``--live``.

It depends only on the standard library.
"""

from __future__ import annotations

import argparse
import os
import platform
import subprocess
import sys
import tempfile
from collections.abc import Mapping
from pathlib import Path


class ReleaseE2EError(Exception):
    """Raised when the expected release binary is missing or unusable."""


def binary_name(system: str | None = None) -> str:
    """Return the release executable file name for an operating system.

    Args:
        system: Operating system name such as ``"Windows"`` or ``"Linux"``.
            Defaults to the current operating system.

    Returns:
        ``zxcp.exe`` on Windows, otherwise ``zxcp``.
    """
    name = system if system is not None else platform.system()
    if name in ("Windows", "nt"):
        return "zxcp.exe"
    return "zxcp"


def binary_path(
    root: Path, system: str | None = None, environ: Mapping[str, str] | None = None
) -> Path:
    """Return the expected release binary path under a checkout root.

    Cargo writes to ``CARGO_TARGET_DIR`` when it is set, so the binary
    is looked for there. A relative value resolves against the
    checkout root, matching how Cargo resolves it for a build run
    from the root.

    Args:
        root: Repository root directory.
        system: Operating system name used to select the file name.
            Defaults to the current operating system.
        environ: Environment mapping to read ``CARGO_TARGET_DIR``
            from. Defaults to the process environment.

    Returns:
        The path ``target/release/zxcp`` (or the Windows executable
        name), under ``CARGO_TARGET_DIR`` when that is set.
    """
    if environ is None:
        environ = os.environ
    raw = environ.get("CARGO_TARGET_DIR", "")
    if not raw:
        target_dir = root / "target"
    else:
        configured = Path(raw)
        target_dir = configured if configured.is_absolute() else root / configured
    return target_dir / "release" / binary_name(system)


def bridge_jar_path(root: Path) -> Path:
    """Return the bridge JAR path produced by the bridge build script.

    Args:
        root: Repository root directory.

    Returns:
        The expected ``bridge-jvm/build/libs/bridge.jar`` path.
    """
    return root / "bridge-jvm" / "build" / "libs" / "bridge.jar"


def verify_binary(path: Path) -> None:
    """Check that the release binary exists and can be executed.

    Args:
        path: Release binary path to check.

    Raises:
        ReleaseE2EError: If the file is missing or is not executable.
    """
    if not path.is_file():
        raise ReleaseE2EError(f"release binary not found: {path}")
    if os.name != "nt" and platform.system() != "Windows" and not os.access(path, os.X_OK):
        raise ReleaseE2EError(f"release binary is not executable: {path}")


def bridge_build_command(root: Path) -> list[str]:
    """Return the command that builds the bridge JAR when it is missing.

    Args:
        root: Repository root directory.

    Returns:
        The argument list for ``subprocess.run``.
    """
    return [sys.executable, str(root / "scripts" / "build-bridge.py")]


def build_command() -> list[str]:
    """Return the optimized build command for the workspace.

    Returns:
        The argument list for ``subprocess.run``.
    """
    return ["cargo", "build", "--release", "--locked"]


def smoke_commands(binary: Path, data_dir: Path) -> list[list[str]]:
    """Return direct smoke commands to run against the release binary.

    Args:
        binary: Release binary to execute.
        data_dir: Temporary data directory for the stateful smoke command.

    Returns:
        Help, version, and one JSON state command, in run order.
    """
    executable = str(binary)
    return [
        [executable, "--help"],
        [executable, "--version"],
        [executable, "--json", "--data-dir", str(data_dir), "repo", "list"],
    ]


def e2e_command() -> list[str]:
    """Return the binary-level test command.

    Returns:
        The argument list for ``subprocess.run``.
    """
    return [
        "cargo",
        "test",
        "-p",
        "zxcp-cli",
        "--locked",
        "--release",
        "--test",
        "e2e",
    ]


def run_command(command: list[str], cwd: Path, env: Mapping[str, str] | None = None) -> int:
    """Run one command, printing the command and its result.

    Args:
        command: Command and arguments to run without a shell.
        cwd: Working directory for the command.
        env: Environment entries for the command. ``None`` inherits the
            current environment.

    Returns:
        The command exit code, or one when the command cannot start.
    """
    print(f"$ {' '.join(command)}", flush=True)
    try:
        result = subprocess.run(
            command,
            cwd=cwd,
            env=dict(env) if env is not None else None,
            check=False,
        )
    except OSError as error:
        print(f"FAIL: {' '.join(command)} ({error})", file=sys.stderr)
        return 1
    label = "PASS" if result.returncode == 0 else "FAIL"
    print(f"{label}: {' '.join(command)}", flush=True)
    return result.returncode


def supported_live_platform(system: str | None = None, machine: str | None = None) -> bool:
    """Report whether this host matches the live test platform.

    Args:
        system: Operating system name. Defaults to the current system.
        machine: Machine architecture name. Defaults to the current machine.

    Returns:
        True only on Linux x64, the one platform with a live test.
    """
    os_name = system if system is not None else platform.system()
    arch = machine if machine is not None else platform.machine()
    return os_name == "Linux" and arch == "x86_64"


def _exit_code(result: int) -> int:
    """Return the exit code a finished command should propagate.

    Args:
        result: Exit code reported for the command.

    Returns:
        The code unchanged when it is zero or positive, otherwise one.
    """
    if result == 0:
        return 0
    return result if result > 0 else 1


def run_release_e2e(root: Path, live: bool = False) -> int:
    """Build the release binary and test it as a separate process.

    Args:
        root: Repository root directory.
        live: Whether to enable the live network test in the suite.

    Returns:
        Zero when every step passes, otherwise the failing exit code
        (normalized to one for signal deaths and startup failures).
    """
    if live and not supported_live_platform():
        print(
            "error: --live needs Linux x64; the live test refuses every other platform",
            file=sys.stderr,
        )
        return 1
    try:
        if not bridge_jar_path(root).is_file():
            result = run_command(bridge_build_command(root), root)
            if result != 0:
                return _exit_code(result)
        result = run_command(build_command(), root)
        if result != 0:
            return _exit_code(result)
        binary = binary_path(root)
        verify_binary(binary)
        with tempfile.TemporaryDirectory() as directory:
            data_dir = Path(directory) / "data"
            for command in smoke_commands(binary, data_dir):
                result = run_command(command, root)
                if result != 0:
                    return _exit_code(result)
        env = dict(os.environ)
        env["ZXCP_BIN"] = str(binary)
        env["ZXCP_E2E_LIVE"] = "1" if live else "0"
        result = run_command(e2e_command(), root, env=env)
        return _exit_code(result)
    except ReleaseE2EError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


def main(argv: list[str] | None = None) -> int:
    """Build and test the release binary for this checkout.

    Args:
        argv: Command-line arguments. Defaults to ``sys.argv`` handling
            in ``argparse``.

    Returns:
        Zero on success, otherwise the first failing step's exit code.
    """
    parser = argparse.ArgumentParser(
        description="Build the release binary and run binary-level tests against it."
    )
    parser.add_argument(
        "--live",
        action="store_true",
        help="also run the live network test (off by default)",
    )
    args = parser.parse_args(argv)
    root = Path(__file__).resolve().parent.parent
    return run_release_e2e(root, live=args.live)


if __name__ == "__main__":
    sys.exit(main())
