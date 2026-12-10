# SPDX-License-Identifier: GPL-3.0-or-later

"""Run the project quality gates.

The gates run in a fixed order and stop at the first failure. The
Python lint and format checks run only when a script under ``scripts/``
has changed. Change detection resolves a base ref at runtime, in this
order: the ``--base`` argument, the ``ZXCP_CHECK_BASE`` environment
variable, ``GITHUB_BASE_REF`` in CI, the current branch upstream, the
``origin/HEAD`` default-branch ref, the parent of ``HEAD``, and finally
``HEAD`` with working-tree changes only. Staged and unstaged
changes are always included, so detection works both before and after
a commit. A base that cannot be resolved falls back to the next option
with a printed note; detection never fails because no base exists.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import os
import platform
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import urllib.error
import urllib.request
from collections.abc import Callable, Mapping
from pathlib import Path

RUFF_COMMANDS: list[list[str]] = [
    ["uv", "run", "--locked", "ruff", "format", "--check", "."],
    ["uv", "run", "--locked", "ruff", "check", "."],
]

ACTIONLINT_VERSION = "1.7.12"
ACTIONLINT_DOWNLOAD_TIMEOUT_SECONDS = 30
ACTIONLINT_MAX_DOWNLOAD_BYTES = 16 * 1024 * 1024
ACTIONLINT_SHA256: dict[tuple[str, str], str] = {
    ("Linux", "x86_64"): "8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8",
}


def wrapper_path(project_dir: Path) -> Path:
    """Return the Gradle wrapper path for the current operating system.

    Args:
        project_dir: Directory that holds the Gradle wrapper.

    Returns:
        Path to ``gradlew.bat`` on Windows, otherwise to ``gradlew``.
    """
    name = "gradlew.bat" if platform.system() == "Windows" or os.name == "nt" else "gradlew"
    return project_dir / name


def wrapper_command(project_dir: Path, *args: str) -> list[str]:
    """Return the command that runs the Gradle wrapper with the given tasks.

    This function runs the batch wrapper through the interpreter named
    by ``COMSPEC``. Because the caller sets the working directory, the
    wrapper name needs no quotes and a spaced checkout path stays intact.

    Args:
        project_dir: Directory that holds the Gradle wrapper.
        args: Gradle task names to run.

    Returns:
        The full argument list for ``subprocess.run``.
    """
    wrapper = wrapper_path(project_dir)
    if platform.system() == "Windows" or os.name == "nt":
        return [os.environ.get("COMSPEC", "cmd.exe"), "/c", wrapper.name, *args]
    return [str(wrapper), *args]


SCOPES: tuple[str, ...] = ("python", "rust", "jvm", "workflow")


def select_scopes(raw: str) -> tuple[str, ...]:
    """Select gate scopes from a comma-separated option value.

    Args:
        raw: Comma-separated scope names, such as ``"rust,jvm"``.

    Returns:
        Selected scopes in canonical run order, without duplicates.

    Raises:
        ValueError: If the value is empty or names an unknown scope.
    """
    requested = [part.strip() for part in raw.split(",")]
    if any(not part for part in requested):
        raise ValueError("scope list must not contain empty entries")
    unknown = [part for part in requested if part not in SCOPES]
    if unknown:
        raise ValueError(f"unknown scope(s): {', '.join(unknown)}")
    return tuple(scope for scope in SCOPES if scope in requested)


def rust_commands(root: Path) -> list[tuple[list[str], Path]]:
    """Return the Rust gate commands and their working directories.

    Args:
        root: Repository root directory.

    Returns:
        Cargo commands in run order, each paired with its directory.
    """
    return [
        (["cargo", "fmt", "--all", "--check"], root),
        (
            [
                "cargo",
                "clippy",
                "--workspace",
                "--all-targets",
                "--all-features",
                "--locked",
                "--",
                "-D",
                "warnings",
            ],
            root,
        ),
        (["cargo", "test", "--workspace", "--locked"], root),
        (["cargo", "doc", "--workspace", "--no-deps", "--locked"], root),
    ]


def jvm_commands(root: Path) -> list[tuple[list[str], Path]]:
    """Return the JVM gate command and its working directory.

    Args:
        root: Repository root directory.

    Returns:
        The Gradle command paired with the bridge project directory.
    """
    bridge_project = root / "bridge-jvm"
    return [
        (
            wrapper_command(bridge_project, "ktlintCheck", "detekt", "test", "build"),
            bridge_project,
        )
    ]


def workflow_files(root: Path) -> list[str]:
    """Return workflow YAML files to lint, in stable order.

    Args:
        root: Repository root directory.

    Returns:
        Repository-relative paths to workflow YAML files.
    """
    workflows = root / ".github" / "workflows"
    files = [*workflows.glob("*.yml"), *workflows.glob("*.yaml")]
    return sorted(str(path.relative_to(root)) for path in files)


def _actionlint_archive_name() -> str:
    """Return the pinned actionlint archive name for this platform.

    Returns:
        Archive file name for the current platform.

    Raises:
        RuntimeError: If no pinned archive is known for the platform.
    """
    system = platform.system()
    machine = platform.machine()
    key = (system, machine)
    if key not in ACTIONLINT_SHA256:
        supported = ", ".join(f"{name}/{arch}" for name, arch in ACTIONLINT_SHA256)
        raise RuntimeError(
            "no pinned actionlint archive for "
            f"{system}/{machine}; install actionlint {ACTIONLINT_VERSION} "
            f"or use a supported platform ({supported})"
        )
    suffix = {"x86_64": "amd64"}[machine]
    name = {"Linux": "linux"}[system]
    return f"actionlint_{ACTIONLINT_VERSION}_{name}_{suffix}.tar.gz"


def resolve_actionlint() -> tuple[Path, tempfile.TemporaryDirectory[str] | None]:
    """Return an actionlint binary path, downloading a pinned copy if needed.

    Returns:
        The binary path and a temporary directory that must stay alive while the
        binary is used, or ``None`` when a PATH-installed binary is used.

    Raises:
        RuntimeError: If the platform is unsupported or the download is invalid.
    """
    found = shutil.which("actionlint")
    if found:
        return Path(found), None
    archive_name = _actionlint_archive_name()
    key = (platform.system(), platform.machine())
    expected = ACTIONLINT_SHA256[key]
    temp = tempfile.TemporaryDirectory()
    try:
        archive = Path(temp.name) / archive_name
        url = (
            "https://github.com/rhysd/actionlint/releases/download/"
            f"v{ACTIONLINT_VERSION}/{archive_name}"
        )
        with (
            urllib.request.urlopen(url, timeout=ACTIONLINT_DOWNLOAD_TIMEOUT_SECONDS) as response,
            archive.open("wb") as output,
        ):
            total = 0
            while True:
                chunk = response.read(64 * 1024)
                if not chunk:
                    break
                total += len(chunk)
                if total > ACTIONLINT_MAX_DOWNLOAD_BYTES:
                    raise RuntimeError(
                        f"actionlint archive exceeds {ACTIONLINT_MAX_DOWNLOAD_BYTES} byte limit"
                    )
                output.write(chunk)
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        if digest != expected:
            raise RuntimeError(
                f"actionlint archive checksum mismatch: expected {expected}, got {digest}"
            )
        with tarfile.open(archive) as tar:
            try:
                tar.extract("actionlint", path=temp.name, filter="data")
            except TypeError:
                tar.extract("actionlint", path=temp.name)
        binary = Path(temp.name) / "actionlint"
        binary.chmod(binary.stat().st_mode | 0o755)
    except Exception:
        temp.cleanup()
        raise
    return binary, temp


def run_workflow_checks(root: Path) -> int:
    """Run actionlint on workflow files.

    Args:
        root: Repository root directory.

    Returns:
        Zero when the check passes or is skipped, otherwise the failing exit code.
    """
    files = workflow_files(root)
    if not files:
        print("actionlint: skipped (no workflow files)")
        return 0
    try:
        binary, temp = resolve_actionlint()
    except (
        OSError,
        RuntimeError,
        tarfile.TarError,
        urllib.error.URLError,
        http.client.HTTPException,
    ) as error:
        if isinstance(error, (TimeoutError, socket.timeout)):
            print(
                f"FAIL: actionlint (download timed out after {ACTIONLINT_DOWNLOAD_TIMEOUT_SECONDS}s: {error})",
                file=sys.stderr,
            )
        else:
            print(f"FAIL: actionlint ({error})", file=sys.stderr)
        return 1
    try:
        command = [str(binary), *files]
        result = run_command(command, root)
        if result != 0:
            print(f"FAIL: stopping after {' '.join(command)}", file=sys.stderr)
            return result if result > 0 else 1
        return 0
    finally:
        if temp is not None:
            temp.cleanup()


def run_command(command: list[str], cwd: Path) -> int:
    """Run one command, printing the command and its result.

    Args:
        command: Command and arguments to run without a shell.
        cwd: Working directory for the command.

    Returns:
        The command exit code, or one when the command cannot start.
    """
    print(f"$ {' '.join(command)}", flush=True)
    try:
        result = subprocess.run(command, cwd=cwd, check=False)
    except OSError as error:
        print(f"FAIL: {' '.join(command)} ({error})", file=sys.stderr)
        return 1
    label = "PASS" if result.returncode == 0 else "FAIL"
    print(f"{label}: {' '.join(command)}", flush=True)
    return result.returncode


def _git_text(root: Path, args: list[str]) -> str | None:
    """Run a git command and return its decoded stdout.

    Decoding uses surrogateescape, so a path whose bytes are not valid
    UTF-8 in the locale comes back with surrogate escapes instead of
    raising. Callers only test ASCII prefixes and suffixes on paths,
    so escaped bytes are harmless.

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


def _git_lines(root: Path, args: list[str]) -> list[str] | None:
    """Run a git command and return its output lines.

    Args:
        root: Repository root directory.
        args: Arguments after ``git``.

    Returns:
        Output lines on success, or ``None`` when git is unavailable or
        the command fails.
    """
    text = _git_text(root, args)
    if text is None:
        return None
    return [line.strip() for line in text.splitlines() if line.strip()]


def _git_paths(root: Path, args: list[str]) -> list[str] | None:
    """Run a git command that lists paths and return the raw paths.

    Callers pass ``-z`` so Git reports paths NUL-terminated and without
    the display quoting it applies to unusual names. Entries are
    returned exactly as Git reports them; no stripping happens, so a
    name with spaces survives intact.

    Args:
        root: Repository root directory.
        args: Arguments after ``git``, including ``-z``.

    Returns:
        Paths on success, or ``None`` when git is unavailable or
        the command fails.
    """
    text = _git_text(root, args)
    if text is None:
        return None
    return [path for path in text.split("\0") if path]


PYTHON_TOOLING_FILES: tuple[str, ...] = ("pyproject.toml", ".gitignore")


def _is_python_check_file(path: str) -> bool:
    """Return whether a repository-relative path triggers the Python checks.

    Scripts directly under ``scripts/``, test modules under
    ``scripts/tests/``, and the Python tooling files at the ``scripts/``
    root count; other nested paths do not. Tooling files count because
    an invalid Ruff configuration must fail here rather than merge
    green while Ruff itself is skipped.
    """
    if not path.startswith("scripts/"):
        return False
    remainder = path[len("scripts/") :]
    if remainder in PYTHON_TOOLING_FILES:
        return True
    if not remainder.endswith(".py"):
        return False
    return "/" not in remainder or remainder.startswith("tests/")


def _merge_base(
    root: Path,
    explicit_base: str | None,
    environ: Mapping[str, str],
    collect: Callable[[list[str]], list[str] | None],
) -> tuple[str | None, list[str]]:
    """Resolve a merge-base SHA from the first base candidate that works.

    Candidates are tried in order: the explicit base, the
    ``ZXCP_CHECK_BASE`` environment variable, ``GITHUB_BASE_REF`` (as
    ``origin/<ref>`` first, then the plain ref), the current branch
    upstream, ``origin/HEAD``, and the parent of ``HEAD``. An all-zero
    SHA candidate is ignored because it names no commit.

    Args:
        root: Repository root directory.
        explicit_base: Base ref from the command line, if given.
        environ: Environment mapping to read base settings from.
        collect: Function running a git command and returning lines.

    Returns:
        The merge-base SHA or ``None``, plus notes describing any
        fallback that happened.
    """
    candidates: list[str] = []
    if explicit_base:
        candidates.append(explicit_base)
    env_base = environ.get("ZXCP_CHECK_BASE", "").strip()
    if env_base:
        candidates.append(env_base)
    github_ref = environ.get("GITHUB_BASE_REF", "").strip()
    if github_ref:
        candidates.append(f"origin/{github_ref}")
        candidates.append(github_ref)
    upstream = collect(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"])
    if upstream:
        candidates.append(upstream[0])
    candidates.append("origin/HEAD")
    candidates.append("HEAD^")

    notes: list[str] = []
    seen: set[str] = set()
    for candidate in candidates:
        if candidate in seen:
            continue
        seen.add(candidate)
        if candidate.strip("0") == "" and candidate.strip() != "":
            notes.append("note: zero SHA base ignored; falling back")
            continue
        lines = collect(["merge-base", candidate, "HEAD"])
        if lines:
            return lines[0], notes
        notes.append(f"note: base '{candidate}' could not be resolved; falling back")
    notes.append(
        "note: no base branch could be resolved; comparing working tree changes against HEAD only"
    )
    return None, notes


def changed_python_scripts(
    root: Path,
    explicit_base: str | None = None,
    environ: Mapping[str, str] | None = None,
) -> tuple[set[str], bool, list[str]]:
    """Find Python check files under ``scripts/`` that have changed.

    The base ref is resolved at runtime (see the module docstring) and
    committed changes since the merge base are combined with staged,
    unstaged, and untracked changes. When git cannot answer at all,
    every current script counts as changed so the Python checks are
    never skipped silently.

    Args:
        root: Repository root directory.
        explicit_base: Base ref from the command line, if given.
        environ: Environment mapping to read base settings from.
            Defaults to the process environment.

    Returns:
        Changed script paths relative to the root, whether a merge
        base was used, and notes describing any fallback.
    """
    if environ is None:
        environ = os.environ
    changed: set[str] = set()
    git_responded = False

    def collect(args: list[str]) -> list[str] | None:
        nonlocal git_responded
        lines = _git_lines(root, args)
        if lines is not None:
            git_responded = True
        return lines

    def collect_paths(args: list[str]) -> list[str] | None:
        nonlocal git_responded
        paths = _git_paths(root, args)
        if paths is not None:
            git_responded = True
        return paths

    base_sha, notes = _merge_base(root, explicit_base, environ, collect)
    undetected = False
    if base_sha is not None:
        committed = collect_paths(
            ["diff", "-z", "--name-only", base_sha, "HEAD", "--no-renames", "--", "scripts"]
        )
        if committed is None:
            undetected = True
        elif committed:
            changed.update(committed)
    for args in (
        ["diff", "-z", "--name-only", "--no-renames", "--", "scripts"],
        ["diff", "-z", "--cached", "--name-only", "--no-renames", "--", "scripts"],
        ["ls-files", "-z", "--others", "--exclude-standard", "--", "scripts"],
    ):
        lines = collect_paths(args)
        if lines is None:
            undetected = True
        elif lines:
            changed.update(lines)

    scripts = {path for path in changed if _is_python_check_file(path)}
    if not git_responded or undetected:
        found: set[str] = set()
        for entry in sorted((root / "scripts").glob("*.py")):
            if entry.is_file():
                found.add(f"scripts/{entry.name}")
        for name in PYTHON_TOOLING_FILES:
            if (root / "scripts" / name).is_file():
                found.add(f"scripts/{name}")
        tests_dir = root / "scripts" / "tests"
        if tests_dir.is_dir():
            for entry in sorted(tests_dir.rglob("*.py")):
                if entry.is_file():
                    found.add(entry.relative_to(root).as_posix())
        scripts = found
    return scripts, base_sha is not None, notes


def _scope_argument(raw: str) -> tuple[str, ...]:
    """Parse the ``--only`` option value into canonical scope order.

    Args:
        raw: Comma-separated scope names from the command line.

    Returns:
        Selected scopes in canonical run order.

    Raises:
        argparse.ArgumentTypeError: If the value selects no scope or
            names an unknown one.
    """
    try:
        return select_scopes(raw)
    except ValueError as error:
        raise argparse.ArgumentTypeError(str(error)) from error


def run_python_checks(root: Path, explicit_base: str | None = None) -> int:
    """Run the conditional Python checks for changed scripts.

    Args:
        root: Repository root directory.
        explicit_base: Base ref from the command line, if given.

    Returns:
        Zero when the checks pass or are skipped, otherwise the first
        failing exit code (one when a command cannot start).
    """
    changed, _used_base, notes = changed_python_scripts(root, explicit_base=explicit_base)
    for note in notes:
        print(note)
    if not changed:
        print("ruff: skipped (no Python script changes)")
    else:
        for command in RUFF_COMMANDS:
            result = run_command(command, root / "scripts")
            if result != 0:
                print(f"FAIL: stopping after {' '.join(command)}", file=sys.stderr)
                return result if result > 0 else 1
    unittest_command = [
        sys.executable,
        "-m",
        "unittest",
        "discover",
        "-s",
        "scripts/tests",
        "-t",
        "scripts",
    ]
    result = run_command(unittest_command, root)
    if result != 0:
        print(f"FAIL: stopping after {' '.join(unittest_command)}", file=sys.stderr)
        return result if result > 0 else 1
    return 0


def main(argv: list[str] | None = None) -> int:
    """Run the quality gates for this checkout.

    The cheap Python checks run first so a format error or a broken
    change detector fails in seconds; the documented gates then run in
    their fixed order.

    Args:
        argv: Command-line arguments. Defaults to ``sys.argv`` handling
            in ``argparse``.

    Returns:
        Zero when every gate passes, otherwise the first failing exit
        code (one when a command cannot start).
    """
    parser = argparse.ArgumentParser(description="Run the project quality gates.")
    parser.add_argument(
        "--base",
        default=None,
        help="branch or ref to compare script changes against",
    )
    parser.add_argument(
        "--only",
        type=_scope_argument,
        default=SCOPES,
        metavar="SCOPES",
        help="comma-separated scopes to run: python, rust, jvm, workflow (default: all)",
    )
    args = parser.parse_args(argv)

    root = Path(__file__).resolve().parent.parent
    for scope in args.only:
        print(f"== scope: {scope} ==", flush=True)
        if scope == "python":
            result = run_python_checks(root, explicit_base=args.base)
            commands: list[tuple[list[str], Path]] = []
        elif scope == "rust":
            result = 0
            commands = rust_commands(root)
        elif scope == "jvm":
            result = 0
            commands = jvm_commands(root)
        else:
            result = run_workflow_checks(root)
            commands = []
        if result != 0:
            return result if result > 0 else 1
        for command, cwd in commands:
            result = run_command(command, cwd)
            if result != 0:
                print(f"FAIL: stopping after {' '.join(command)}", file=sys.stderr)
                return result if result > 0 else 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
