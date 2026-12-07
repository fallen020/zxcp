# SPDX-License-Identifier: GPL-3.0-or-later

"""Build the bridge JAR from the Kotlin project.

The script checks for a Java version at or above the required major
version, then runs the Gradle wrapper task that produces
``bridge-jvm/build/libs/bridge.jar``. It uses only the standard library
and works on Linux, macOS, and Windows.
"""

from __future__ import annotations

import os
import platform
import re
import subprocess
import sys
from pathlib import Path

MIN_JAVA_MAJOR = 21
BRIDGE_JAR_TASK = "bridgeJar"

_VERSION_PATTERN = re.compile(r'version\s+"([^"]+)"')


class BuildBridgeError(Exception):
    """Raised when a build prerequisite is missing or unusable."""


def gradle_command(wrapper: Path, system: str, *args: str) -> list[str]:
    """Return the command that runs the Gradle wrapper with the given tasks.

    This function runs the batch wrapper through the interpreter named
    by ``COMSPEC``. Because the caller sets the working directory, the
    wrapper name needs no quotes and a spaced checkout path stays intact.

    Args:
        wrapper: Path to the Gradle wrapper script.
        system: Operating system name as in :func:`wrapper_script_name`.
        args: Gradle task names to run.

    Returns:
        The full argument list for ``subprocess.run``.
    """
    if system in ("Windows", "nt"):
        return [os.environ.get("COMSPEC", "cmd.exe"), "/c", wrapper.name, *args]
    return [str(wrapper), *args]


def wrapper_script_name(system: str) -> str:
    """Return the Gradle wrapper file name for an operating system.

    Args:
        system: Operating system name as reported by ``platform.system()``,
            or the ``os.name`` value ``"nt"`` for Windows.

    Returns:
        ``gradlew.bat`` on Windows, otherwise ``gradlew``.
    """
    if system in ("Windows", "nt"):
        return "gradlew.bat"
    return "gradlew"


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
        name = "java.exe" if os.name == "nt" or platform.system() == "Windows" else "java"
        return str(Path(java_home) / "bin" / name)
    return "java"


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
    output = result.stderr or result.stdout
    if result.returncode != 0:
        raise BuildBridgeError(
            f"Java 21 or newer is required but `{executable} -version` "
            f"failed with exit code {result.returncode}. Install a JDK 21 "
            f"or newer, then run this script again. Output: {output.strip()}"
        )
    major = parse_java_major(output)
    if major is None:
        detail = output.strip() or f"exit code {result.returncode}"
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


def require_wrapper(project_dir: Path, system: str) -> Path:
    """Check that the Gradle wrapper script and JAR are present.

    Args:
        project_dir: Directory that holds the Gradle wrapper.
        system: Operating system name used to select the wrapper script.

    Returns:
        Path to the wrapper script to run.

    Raises:
        BuildBridgeError: If the wrapper script or the wrapper JAR is
            missing.
    """
    wrapper = project_dir / wrapper_script_name(system)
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


def run_build(project_dir: Path, system: str | None = None) -> int:
    """Build the bridge JAR in the given project directory.

    Args:
        project_dir: Directory that holds the Gradle wrapper.
        system: Operating system name used to select the wrapper script.
            Defaults to the current operating system.

    Returns:
        Zero on success, otherwise the Gradle wrapper exit code.

    Raises:
        BuildBridgeError: If a build prerequisite is missing or the JAR
            was not produced.
    """
    check_java_major()
    wrapper = require_wrapper(project_dir, system if system is not None else _current_system())
    command = gradle_command(
        wrapper,
        system if system is not None else _current_system(),
        BRIDGE_JAR_TASK,
    )
    result = subprocess.run(
        command,
        check=False,
        cwd=project_dir,
    )
    if result.returncode != 0:
        return result.returncode
    jar = project_dir / "build" / "libs" / "bridge.jar"
    if not jar.is_file():
        raise BuildBridgeError(f"Gradle finished without producing the expected JAR: {jar}")
    print(f"Built {jar}")
    return 0


def _current_system() -> str:
    """Return the current operating system name for wrapper selection."""
    return platform.system() or os.name


def main() -> int:
    """Build the bridge JAR for this checkout.

    Returns:
        Zero on success, one for a missing prerequisite or OS-level
        failure, otherwise the Gradle wrapper exit code.
    """
    root = Path(__file__).resolve().parent.parent
    try:
        return run_build(root / "bridge-jvm")
    except BuildBridgeError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    except OSError as error:
        print(f"error: cannot run the Gradle wrapper: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
