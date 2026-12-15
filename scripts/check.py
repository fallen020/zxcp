# SPDX-License-Identifier: GPL-3.0-or-later

"""Run the project quality gates.

The gates run in canonical scope order (python, rust, jvm, workflow)
and stop at the first failure by default; ``--keep-going`` runs the
rest, ``--jobs`` runs scope lanes in parallel, and bridge changes run
the JVM step before the Rust steps. The Python lint and format checks
run only when a script under ``scripts/`` has changed. Change detection resolves a base ref at runtime, in this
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
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import textwrap
import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path

import zxcp_ci
from zxcp_ci import Step

SCOPES: tuple[str, ...] = ("python", "rust", "jvm", "workflow")


@dataclass(frozen=True)
class Ctx:
    """Context passed to gate step builders.

    Attributes:
        windows: Force the Windows Gradle form when set.
        python_changed: Whether Python check files changed.
        force_python: Run Python tooling steps even without changes.
    """

    windows: bool | None = None
    python_changed: bool = False
    force_python: bool = False


def _rerun(step_id: str) -> str:
    """Return the rerun command for a check step.

    Args:
        step_id: Stable step identifier.

    Returns:
        Command that reruns only this step.
    """
    return f"uv run scripts/check.py --only {step_id}"


def python_steps(root: Path, ctx: Ctx) -> list[Step]:
    """Build the Python gate steps.

    Args:
        root: Repository root directory.
        ctx: Builder context.

    Returns:
        Ruff format, Ruff check, and unittest steps in run order.
    """
    skip = "" if (ctx.force_python or ctx.python_changed) else "no python changes"
    scripts = root / "scripts"
    return [
        Step(
            id="python:ruff-format",
            cmd=("uv", "run", "--locked", "ruff", "format", "--check", "."),
            fix=("uv", "run", "--locked", "ruff", "format", "."),
            cwd=scripts,
            hint="run with --fix to apply formatting",
            rerun=_rerun("python:ruff-format"),
            skip_reason=skip,
        ),
        Step(
            id="python:ruff-check",
            cmd=("uv", "run", "--locked", "ruff", "check", "."),
            cwd=scripts,
            rerun=_rerun("python:ruff-check"),
            skip_reason=skip,
        ),
        Step(
            id="python:unittest",
            cmd=(
                sys.executable,
                "-m",
                "unittest",
                "discover",
                "-s",
                "scripts/tests",
                "-t",
                "scripts",
            ),
            cwd=root,
            hint="run the failing test file directly for detail",
            rerun=_rerun("python:unittest"),
        ),
    ]


def rust_steps(root: Path, ctx: Ctx) -> list[Step]:
    """Build the Rust gate steps.

    Args:
        root: Repository root directory.
        ctx: Builder context.

    Returns:
        Format, Clippy, test, and doc steps in run order.
    """
    del ctx
    return [
        Step(
            id="rust:fmt",
            cmd=("cargo", "fmt", "--all", "--check"),
            fix=("cargo", "fmt", "--all"),
            cwd=root,
            hint="run with --fix to apply formatting",
            rerun=_rerun("rust:fmt"),
        ),
        Step(
            id="rust:clippy",
            cmd=(
                "cargo",
                "clippy",
                "--workspace",
                "--all-targets",
                "--all-features",
                "--locked",
                "--",
                "-D",
                "warnings",
            ),
            cwd=root,
            rerun=_rerun("rust:clippy"),
        ),
        Step(
            id="rust:test",
            cmd=("cargo", "test", "--workspace", "--locked"),
            cwd=root,
            rerun=_rerun("rust:test"),
        ),
        Step(
            id="rust:doc",
            cmd=("cargo", "doc", "--workspace", "--no-deps", "--locked"),
            cwd=root,
            rerun=_rerun("rust:doc"),
        ),
    ]


def jvm_steps(root: Path, ctx: Ctx) -> list[Step]:
    """Build the JVM gate step.

    Args:
        root: Repository root directory.
        ctx: Builder context.

    Returns:
        The single Gradle step paired with the bridge project.
    """
    bridge_project = root / "bridge-jvm"
    command = zxcp_ci.gradle_wrapper_command(
        bridge_project,
        "ktlintCheck",
        "detekt",
        "check",
        "bridgeJar",
        windows=ctx.windows,
    )
    return [
        Step(
            id="jvm:gradle",
            cmd=tuple(command),
            cwd=bridge_project,
            rerun=_rerun("jvm:gradle"),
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


ACTIONLINT_INSTALL_URL = "https://github.com/rhysd/actionlint/releases"
ACTIONLINT_MISSING_REASON = f"actionlint not found on PATH - install from {ACTIONLINT_INSTALL_URL}"
ACTIONLINT_INSTALL_HINT = (
    "actionlint not found on PATH - install from "
    f"{ACTIONLINT_INSTALL_URL} and re-run; workflow lint skipped"
)


def workflow_steps(root: Path, ctx: Ctx) -> list[Step]:
    """Build the workflow lint step (PATH actionlint only).

    Args:
        root: Repository root directory.
        ctx: Builder context.

    Returns:
        The actionlint step, or a skip when no workflow files exist
        or actionlint is not on PATH.
    """
    del ctx
    files = workflow_files(root)
    if not files:
        return [
            Step(
                id="workflow:actionlint",
                cmd=(),
                cwd=root,
                rerun=_rerun("workflow:actionlint"),
                skip_reason="no workflow files",
            )
        ]
    binary = shutil.which("actionlint")
    if binary is None:
        return [
            Step(
                id="workflow:actionlint",
                cmd=(),
                cwd=root,
                rerun=_rerun("workflow:actionlint"),
                skip_reason=ACTIONLINT_MISSING_REASON,
            )
        ]
    return [
        Step(
            id="workflow:actionlint",
            cmd=(binary, *files),
            cwd=root,
            rerun=_rerun("workflow:actionlint"),
        )
    ]


GATES: dict[str, Callable[[Path, Ctx], list[Step]]] = {
    "python": python_steps,
    "rust": rust_steps,
    "jvm": jvm_steps,
    "workflow": workflow_steps,
}

STEP_IDS: dict[str, tuple[str, ...]] = {
    "python": ("python:ruff-format", "python:ruff-check", "python:unittest"),
    "rust": ("rust:fmt", "rust:clippy", "rust:test", "rust:doc"),
    "jvm": ("jvm:gradle",),
    "workflow": ("workflow:actionlint",),
}


def _resolve_only_token(token: str) -> list[str]:
    """Resolve one ``--only`` entry to exact scopes or step ids.

    Exact names win. Otherwise a unique prefix or substring match
    across scope names and step ids is accepted, so ``clippy``
    selects ``rust:clippy``.

    Args:
        token: One comma-separated entry.

    Returns:
        Matched exact scope names or step ids.

    Raises:
        ValueError: If the entry matches nothing or many entries.
    """
    token = token.lower()
    if token in SCOPES:
        return [token]
    known_ids = [step_id for ids in STEP_IDS.values() for step_id in ids]
    if token in known_ids:
        return [token]
    if len(token) < 3:
        raise ValueError(f"--only entry '{token}' is too short; use at least 3 characters")
    scope_prefix = [scope for scope in SCOPES if scope.startswith(token)]
    if len(scope_prefix) == 1:
        return scope_prefix
    candidates = [
        name for name in [*SCOPES, *known_ids] if name.startswith(token) or token in name
    ]
    if len(candidates) == 1:
        return candidates
    if candidates:
        raise ValueError(f"ambiguous --only entry '{token}': matches {', '.join(candidates)}")
    raise ValueError(f"unknown scope(s) or step(s): {token}")


def parse_only(raw: str) -> tuple[tuple[str, ...], tuple[str, ...]]:
    """Parse an ``--only`` value into scopes and step ids.

    Args:
        raw: Comma-separated scope names and step ids.

    Returns:
        Whole scopes named in the value and step ids named in the
        value, each in canonical run order. A step id does not add
        its whole scope; a scope named beside a step runs in full.

    Raises:
        ValueError: If the value is empty or names an unknown entry.
    """
    requested = [part.strip() for part in raw.split(",")]
    if any(not part for part in requested):
        raise ValueError("scope list must not contain empty entries")
    resolved: list[str] = []
    for part in requested:
        resolved.extend(_resolve_only_token(part))
    scopes = tuple(scope for scope in SCOPES if scope in resolved)
    ids = tuple(step_id for scope in SCOPES for step_id in STEP_IDS[scope] if step_id in resolved)
    return scopes, ids


def _scope_argument(raw: str) -> tuple[tuple[str, ...], tuple[str, ...]]:
    """Parse the ``--only`` option value into canonical order.

    Args:
        raw: Comma-separated scopes and step ids from the command line.

    Returns:
        Selected scopes and step ids in canonical run order.

    Raises:
        argparse.ArgumentTypeError: If the value selects nothing valid.
    """
    try:
        return parse_only(raw)
    except ValueError as error:
        raise argparse.ArgumentTypeError(str(error)) from error


PYTHON_TOOLING_FILES: tuple[str, ...] = ("pyproject.toml", ".gitignore", "uv.lock")


def _is_python_check_file(path: str) -> bool:
    """Return whether a repository-relative path triggers the Python checks.

    Scripts directly under ``scripts/``, test modules under
    ``scripts/tests/``, and the Python tooling files at the ``scripts/``
    root count; other nested paths do not. Tooling files count because
    an invalid Ruff configuration must fail here rather than merge
    green while Ruff itself is skipped.

    Args:
        path: Repository-relative path to test.

    Returns:
        True when the path counts as a Python check file.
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


def _git_collectors(
    root: Path,
) -> tuple[
    Callable[[list[str]], list[str] | None],
    Callable[[list[str]], list[str] | None],
    dict[str, bool],
]:
    """Build git collector closures sharing one responded flag.

    Args:
        root: Repository root directory.

    Returns:
        Line collector, path collector, and a mutable state dict
        whose ``responded`` flag is set once any git call succeeds.
    """
    state: dict[str, bool] = {"responded": False}

    def collect(args: list[str]) -> list[str] | None:
        """Run git and return its output lines.

        Args:
            args: Arguments after ``git``.

        Returns:
            Output lines, or ``None`` when git fails.
        """
        lines = zxcp_ci.git_lines(root, args)
        if lines is not None:
            state["responded"] = True
        return lines

    def collect_paths(args: list[str]) -> list[str] | None:
        """Run git and return its raw paths.

        Args:
            args: Arguments after ``git``, including ``-z``.

        Returns:
            Raw paths, or ``None`` when git fails.
        """
        paths = zxcp_ci.git_paths(root, args)
        if paths is not None:
            state["responded"] = True
        return paths

    return collect, collect_paths, state


def changed_python_scripts(
    root: Path,
    explicit_base: str | None = None,
    environ: Mapping[str, str] | None = None,
) -> tuple[set[str], bool, list[str]]:
    """Find Python check files under ``scripts/`` that have changed.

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
    collect, collect_paths, git_state = _git_collectors(root)

    base_sha, notes = _merge_base(explicit_base, environ, collect)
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
    if not git_state["responded"] or undetected:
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


CHANGED_PREFIXES: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("python", ("scripts/",)),
    (
        "rust",
        (
            "crates/",
            "tests/",
            ".cargo/",
            "Cargo.toml",
            "Cargo.lock",
            "rustfmt.toml",
            "rust-toolchain",
            "rust-toolchain.toml",
        ),
    ),
    ("jvm", ("bridge-jvm/",)),
    (
        "workflow",
        (
            ".github/workflows/",
            ".github/actions/",
            ".github/build-setup.yml",
            ".github/dependabot.yml",
        ),
    ),
)

QUICK_STEP_IDS: tuple[str, ...] = (
    "python:ruff-format",
    "python:ruff-check",
    "rust:fmt",
    "rust:clippy",
    "workflow:actionlint",
)


def changed_paths(
    root: Path,
    explicit_base: str | None = None,
    environ: Mapping[str, str] | None = None,
) -> tuple[set[str] | None, list[str]]:
    """Find every repository path changed since the resolved base.

    Args:
        root: Repository root directory.
        explicit_base: Base ref from the command line, if given.
        environ: Environment mapping to read base settings from.
            Defaults to the process environment.

    Returns:
        Changed paths, or ``None`` when git cannot answer (callers
        then treat every scope as changed), plus fallback notes.
    """
    if environ is None:
        environ = os.environ
    changed: set[str] = set()
    collect, collect_paths, git_state = _git_collectors(root)

    base_sha, notes = _merge_base(explicit_base, environ, collect)
    undetected = False
    diff_sets: list[list[str]] = []
    if base_sha is not None:
        diff_sets.append(["diff", "-z", "--name-only", base_sha, "HEAD", "--no-renames"])
    diff_sets.extend(
        [
            ["diff", "-z", "--name-only", "--no-renames"],
            ["diff", "-z", "--cached", "--name-only", "--no-renames"],
            ["ls-files", "-z", "--others", "--exclude-standard"],
        ]
    )
    for args in diff_sets:
        paths = collect_paths(args)
        if paths is None:
            undetected = True
        elif paths:
            changed.update(paths)
    if not git_state["responded"] or undetected:
        return None, notes
    return changed, notes


def changed_scopes(
    root: Path,
    explicit_base: str | None = None,
    environ: Mapping[str, str] | None = None,
) -> tuple[tuple[str, ...], list[str], bool, set[str] | None]:
    """Map changed paths to the scopes they select.

    A change under ``bridge-jvm/`` or to ``scripts/build-bridge.py``
    also selects the rust scope and flags bridge-before-rust order:
    the Rust build embeds the bridge JAR when present, so the JVM
    step must rebuild it first. Unknown changed paths select every
    scope with the same JVM-first order.

    Args:
        root: Repository root directory.
        explicit_base: Base ref from the command line, if given.
        environ: Environment mapping to read base settings from.

    Returns:
        Selected scopes in canonical order, fallback notes, whether
        the JVM step must run before the Rust steps, and the changed
        paths (or ``None`` when git could not answer).
    """
    paths, notes = changed_paths(root, explicit_base=explicit_base, environ=environ)
    if paths is None:
        return SCOPES, notes, True, None
    selected: set[str] = set()
    for scope, prefixes in CHANGED_PREFIXES:
        if any(
            path.startswith(prefix) if prefix.endswith("/") else path == prefix
            for path in paths
            for prefix in prefixes
        ):
            selected.add(scope)
    bridge_changed = any(
        path.startswith("bridge-jvm/") or path == "scripts/build-bridge.py" for path in paths
    )
    if bridge_changed:
        selected.update({"jvm", "rust"})
    scopes = tuple(scope for scope in SCOPES if scope in selected)
    return scopes, notes, bridge_changed, paths


def _selected_steps(
    root: Path,
    ctx: Ctx,
    scopes: tuple[str, ...],
    ids: tuple[str, ...],
    *,
    jvm_first: bool = False,
) -> list[Step]:
    """Build the selected steps in canonical scope order.

    Args:
        root: Repository root directory.
        ctx: Builder context.
        scopes: Whole scopes to run in full, in canonical order.
        ids: Individual steps to run; steps in a whole scope run
            anyway, so naming a scope and its own step runs it once.
        jvm_first: Schedule the JVM step before the Rust steps (used
            when bridge inputs changed; steps are reported in this
            execution order).

    Returns:
        Steps to run, in run order.
    """
    order = [
        scope
        for scope in SCOPES
        if scope in scopes or any(step_id in ids for step_id in STEP_IDS[scope])
    ]
    if jvm_first and "jvm" in order and "rust" in order:
        order.remove("jvm")
        order.insert(order.index("rust"), "jvm")
    steps: list[Step] = []
    for scope in order:
        whole = scope in scopes
        for step in GATES[scope](root, ctx):
            if not whole and step.id not in ids:
                continue
            steps.append(step)
    return steps


def _print_plan(steps: list[Step], reasons: dict[str, str], fmt: str) -> None:
    """Print the steps that would run, with reasons.

    Args:
        steps: Steps that would run, in run order.
        reasons: Scope id to reason string.
        fmt: Resolved output format.
    """

    def reason_for(step: Step) -> str:
        """Return the reason for one step.

        Args:
            step: Step to describe.

        Returns:
            The reason string for the step.
        """
        return step.skip_reason or reasons.get(step.id.split(":", 1)[0], "selected")

    if fmt == "json":
        print(json.dumps(zxcp_ci.steps_payload(steps, reason_for)), flush=True)
        return
    if not steps:
        print("no steps selected", flush=True)
        return
    for line in zxcp_ci.format_step_lines(steps, reason_for):
        print(line, flush=True)


def _working_tree_paths(root: Path) -> set[str]:
    """Return paths differing from HEAD (unstaged, staged, untracked).

    Args:
        root: Repository root directory.

    Returns:
        Repository-relative paths with working-tree differences.
    """
    paths: set[str] = set()
    for args in (
        ["diff", "-z", "--name-only", "--no-renames"],
        ["diff", "-z", "--cached", "--name-only", "--no-renames"],
        ["ls-files", "-z", "--others", "--exclude-standard"],
    ):
        found = zxcp_ci.git_paths(root, args)
        if found:
            paths.update(found)
    return paths


def _file_fingerprint(path: Path) -> str | None:
    """Return a type-based fingerprint of ``path``.

    Regular files fingerprint their bytes and symlinks their target
    text, each under its own domain prefix so file bytes cannot
    collide with a symlink fingerprint, so a link to a device file
    cannot hang the gate by being read as a regular file. Other
    types are skipped.

    Args:
        path: File to fingerprint.

    Returns:
        Hex fingerprint, or ``None`` when unreadable or skipped.
    """
    try:
        mode = path.lstat().st_mode
    except OSError:
        return None
    if stat.S_ISLNK(mode):
        try:
            return hashlib.sha256(b"symlink\0" + os.fsencode(os.readlink(path))).hexdigest()
        except OSError:
            return None
    if not stat.S_ISREG(mode):
        return None
    digest = hashlib.sha256(b"file\0")
    try:
        flags = os.O_RDONLY | getattr(os, "O_BINARY", 0) | getattr(os, "O_NOFOLLOW", 0)
        with open(os.open(path, flags), "rb") as stream:
            if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                return None
            for chunk in iter(lambda: stream.read(65536), b""):
                digest.update(chunk)
    except OSError:
        return None
    return digest.hexdigest()


def _fixed_files(root: Path, before: Mapping[str, str | None]) -> list[str]:
    """Return files rewritten since the ``before`` snapshot.

    A path is reported when it became dirty during the run, or when it
    was already dirty and its bytes changed during the run. Already
    dirty files left untouched are not reported.

    Args:
        root: Repository root directory.
        before: Content fingerprint per path dirty before the run.

    Returns:
        Sorted repository-relative paths the run rewrote.
    """
    after = _working_tree_paths(root)
    return [
        path
        for path in sorted(set(before) | after)
        if path not in before or before[path] != _file_fingerprint(root / path)
    ]


@dataclass(frozen=True)
class DoctorRow:
    """One expected-tool row of the ``--doctor`` report.

    Attributes:
        tool: Tool name shown in the report.
        version: Detected version text when acceptable, else ``None``.
        expected: What the gates expect.
        hint: How to fix a missing or wrong tool.
        detail: What was found instead, for wrong versions.
        required: Whether an unmet row fails ``--doctor`` (exit 3).
    """

    tool: str
    version: str | None
    expected: str
    hint: str
    detail: str = ""
    required: bool = True


def probe_tool_version(name: str) -> str | None:
    """Probe one tool's version output.

    Java is probed at the executable ``JAVA_HOME`` selects, matching
    the Gradle wrappers; other tools resolve through ``PATH``.

    Args:
        name: Tool executable name to look up.

    Returns:
        The tool's full version output, its path when the probe
        itself fails or prints nothing, or ``None`` when missing.
        A failed ``uv`` probe returns ``None`` instead of its path.
    """
    if name == "java":
        java_home = zxcp_ci.java_home_from_env()
        if java_home is None:
            path = shutil.which("java")
        elif not java_home:
            return None
        else:
            exe_name = "java.exe" if zxcp_ci.is_windows() else "java"
            path = str(Path(java_home) / "bin" / exe_name)
    else:
        path = shutil.which(name)
    if path is None:
        return None
    flag = "-version" if name == "java" else "--version"
    try:
        result = subprocess.run(
            [path, flag], capture_output=True, text=True, timeout=10, check=False
        )
    except (OSError, subprocess.TimeoutExpired):
        return None if name == "uv" else path
    if name == "uv" and result.returncode != 0:
        return None
    text = (result.stdout or result.stderr).strip()
    if text:
        return text
    return None if name == "uv" else path


def collect_doctor_rows(
    root: Path,
    probe: Callable[[str], str | None] = probe_tool_version,
) -> list[DoctorRow]:
    """Collect doctor rows comparing tools against gate expectations.

    Args:
        root: Repository root directory.
        probe: Callable returning a tool's version text or ``None``.

    Returns:
        One row per expected tool, in report order.
    """
    java_raw = probe("java")
    java_match = re.search(r'version "(\d+)', java_raw or "")
    java_line = ""
    if java_raw:
        for line in java_raw.splitlines():
            if line.strip().startswith("openjdk version") or "java version" in line:
                java_line = line.strip()
                break
    # The JVM gate (detekt via the Gradle daemon) needs Java 21 exactly;
    # build-bridge alone accepts 21 or newer. Doctor reports the gate.
    java_version = java_line or (java_raw or "").splitlines()[0] if java_raw else None
    if not java_match or int(java_match.group(1)) != 21:
        java_version = None
    cargo_raw = probe("cargo")
    cargo_match = re.search(r"cargo (\d+)\.(\d+)(?:\.(\d+))?", cargo_raw or "")
    cargo_version: str | None = None
    cargo_detail = ""
    if cargo_match:
        cargo_detail = cargo_match.group(0)
        if (int(cargo_match.group(1)), int(cargo_match.group(2))) >= (1, 89):
            cargo_version = cargo_match.group(0)
    elif cargo_raw:
        cargo_detail = cargo_raw.strip().splitlines()[0]
    wrapper = root / "bridge-jvm" / ("gradlew.bat" if zxcp_ci.is_windows() else "gradlew")
    actionlint_probe = probe("actionlint")
    actionlint_found = actionlint_probe.strip().splitlines()[0] if actionlint_probe else None
    git_raw = probe("git")
    uv_raw = probe("uv")
    uv_version: str | None = None
    if uv_raw and re.match(r"uv \d+\.\d+(?:\.\d+)?", uv_raw.strip()):
        uv_version = uv_raw.strip().splitlines()[0]
    return [
        DoctorRow(
            "git",
            git_raw.strip().splitlines()[0] if git_raw else None,
            "any (change detection; optional)",
            "install git",
            required=False,
        ),
        DoctorRow(
            "uv",
            uv_version,
            "any (gate runs pinned Ruff through uv)",
            "install uv",
        ),
        DoctorRow(
            "cargo",
            cargo_version,
            "Rust 1.89 or newer",
            "install Rust 1.89 or newer",
            detail=cargo_detail,
        ),
        DoctorRow(
            "java",
            java_version,
            "Java 21 (JVM gate; detekt fails on newer JDKs)",
            "set JAVA_HOME to a JDK 21 install",
            detail=java_line or (java_raw or "").strip().splitlines()[0] if java_raw else "",
        ),
        DoctorRow(
            "gradle wrapper",
            str(wrapper) if wrapper.is_file() else None,
            "committed wrapper in bridge-jvm/",
            "use a complete checkout that includes the wrapper",
        ),
        DoctorRow(
            "actionlint",
            actionlint_found,
            "any on PATH (CI pins 1.7.12)",
            f"install from {ACTIONLINT_INSTALL_URL}",
            required=False,
        ),
    ]


def format_doctor(
    rows: list[DoctorRow],
    *,
    out_stream: object = None,
    color: bool = False,
) -> str:
    """Format doctor rows in the shared symbol/padding style.

    Args:
        rows: Doctor rows to format.
        out_stream: Stream whose encoding selects symbols.
        color: Emit ANSI colors when True.

    Returns:
        One aligned row per tool, hints wrapped under missing rows.
    """
    ok_symbol, fail_symbol, skip_symbol = zxcp_ci.symbols_for(out_stream)
    width = max((len(row.tool) for row in rows), default=0)

    def paint(code: str, text: str) -> str:
        """Wrap text in color when enabled.

        Args:
            code: ANSI code without trailing ``m``.
            text: Text to wrap.

        Returns:
            Painted or plain text.
        """
        return f"\033[{code}m{text}\033[0m" if color else text

    lines: list[str] = []
    for row in rows:
        if row.version is not None:
            symbol, detail = paint("32", ok_symbol), row.version
        elif row.required:
            symbol, detail = paint("31", fail_symbol), row.detail or "missing"
        else:
            symbol, detail = paint("2", skip_symbol), row.detail or "not found (optional)"
        lines.append(f"{symbol} {row.tool:<{width}} {paint('2', detail)}")
        if row.version is None and row.hint:
            indent = " " * (width + 3)
            wrapped = textwrap.wrap(row.hint, width=max(20, 100 - (width + 3)))
            lines.extend(indent + part for part in wrapped)
    return "\n".join(lines)


STEP_DESCRIPTIONS: dict[str, str] = {
    "python:ruff-format": "Ruff format check",
    "python:ruff-check": "Ruff lint",
    "python:unittest": "scripts unit tests",
    "rust:fmt": "cargo fmt check",
    "rust:clippy": "cargo clippy, warnings denied",
    "rust:test": "cargo test workspace",
    "rust:doc": "cargo doc",
    "jvm:gradle": "Gradle ktlint/detekt/check/bridgeJar",
    "workflow:actionlint": "actionlint on workflows (PATH)",
}


def _help_epilog() -> str:
    """Build the check.py help epilog from the step table.

    Returns:
        Steps-by-scope, selection, exit-code, and example sections.
    """
    sections = []
    for scope in SCOPES:
        pairs = [(sid, STEP_DESCRIPTIONS[sid]) for sid in STEP_IDS[scope]]
        sections.append(f"{scope}:\n" + zxcp_ci.aligned_lines(pairs))
    steps_section = "Steps by scope:\n" + "\n".join(sections)
    selecting = (
        "Selecting steps:\n"
        "  Scopes: python, rust, jvm, workflow.\n"
        "  Step ids: comma-separated, e.g. rust:clippy, python:unittest.\n"
        "  Case-insensitive; unique prefixes of 3+ characters match.\n"
        "  Default: all steps."
    )
    exit_lines = zxcp_ci.aligned_lines(
        [
            ("0", "no step failed (skips allowed)"),
            ("1", "one or more steps failed (real child codes shown)"),
            ("2", "invalid arguments or selection (including zero steps)"),
            ("3", "environment failure or timeout"),
            ("130", "interrupted"),
        ]
    )
    examples = (
        "  uv run scripts/check.py\n"
        "  uv run scripts/check.py --quick\n"
        "  uv run scripts/check.py --only rust\n"
        "  uv run scripts/check.py --only rust:clippy,python:unittest\n"
        "  uv run scripts/check.py --changed\n"
        "  uv run scripts/check.py --plan\n"
        "  uv run scripts/check.py --list\n"
        "  uv run scripts/check.py --fix\n"
        "  uv run scripts/check.py --doctor"
    )
    return (
        steps_section
        + "\n\n"
        + selecting
        + "\n\nExit codes:\n"
        + exit_lines
        + "\n\nExamples:\n"
        + examples
    )


def main(
    argv: list[str] | None = None,
    *,
    runner: zxcp_ci.Runner | None = None,
    reporter: zxcp_ci.Reporter | None = None,
    which: object = None,
    log_dir: Path | None = None,
    doctor_probe: Callable[[str], str | None] | None = None,
) -> int:
    """Run the quality gates for this checkout.

    Args:
        argv: Command-line arguments. Defaults to ``sys.argv`` handling
            in ``argparse``.
        runner: Injected runner for tests. Defaults to a subprocess
            runner honoring ``-v``.
        reporter: Injected reporter for tests.
        which: Tool lookup for preflight in tests.
        log_dir: Per-step log directory. Defaults to
            ``target/zxcp-check`` under the root.
        doctor_probe: Tool version probe for ``--doctor`` in tests.

    Returns:
        Zero when every gate passes, one on a gate failure, two on a
        usage error (from argparse), three on an environment failure,
        and 130 when interrupted. Child exit codes stay visible in
        step results.
    """
    environ = os.environ
    parser = argparse.ArgumentParser(
        description="Run the project quality gates.",
        add_help=False,
        formatter_class=zxcp_ci.help_formatter,
        epilog=_help_epilog(),
    )
    general = parser.add_argument_group("General")
    general.add_argument("-h", "--help", action="help", help="Show this help message and exit.")
    general.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Stream step output live as it runs.",
    )
    general.add_argument(
        "--format",
        choices=("pretty", "plain", "json", "github"),
        default=None,
        help="Output format: pretty, plain, json, or github "
        "(default: github on CI, pretty on a TTY, else plain).",
    )
    general.add_argument(
        "--jobs",
        type=int,
        default=1,
        metavar="N",
        help="Run up to N scope lanes concurrently.",
    )
    general.add_argument(
        "--serial",
        action="store_true",
        help="Force sequential execution.",
    )
    general.add_argument(
        "--timeout",
        type=zxcp_ci.positive_finite_float,
        default=None,
        metavar="SECS",
        help="Set the maximum execution time for each step.",
    )
    selection = parser.add_argument_group("Selection")
    selection.add_argument(
        "--only",
        type=_scope_argument,
        default=(SCOPES, ()),
        metavar="TARGETS",
        help="Run selected scopes or individual steps (comma-separated).",
    )
    selection.add_argument(
        "--base",
        "--since",
        default=None,
        metavar="REF",
        help="Compare changes against a Git reference. Alias: --since.",
    )
    selection.add_argument(
        "--changed",
        action="store_true",
        help="Run only scopes affected by changes since the base reference.",
    )
    selection.add_argument(
        "--list",
        action="store_true",
        help="List selected checks without executing them.",
    )
    selection.add_argument(
        "--plan",
        action="store_true",
        help="Preview affected checks and explain why they were selected.",
    )
    execution = parser.add_argument_group("Execution")
    execution.add_argument(
        "--quick",
        action="store_true",
        help="Run fast checks only.",
    )
    execution.add_argument(
        "--fix",
        action="store_true",
        help="Apply supported automatic formatting fixes.",
    )
    execution.add_argument(
        "--keep-going",
        action="store_true",
        help="Continue running remaining checks after failures.",
    )
    diagnostics = parser.add_argument_group("Diagnostics")
    diagnostics.add_argument(
        "--doctor",
        action="store_true",
        help="Diagnose installed tools and environment requirements.",
    )
    args = parser.parse_args(argv)
    if args.jobs < 1:
        parser.error("--jobs must be at least 1")

    root = zxcp_ci.repo_root()
    fmt = zxcp_ci.resolve_format(args.format, environ, sys.stdout)
    if args.verbose and fmt == "json":
        parser.error("--verbose cannot be combined with --format json")
    if args.doctor:
        rows = collect_doctor_rows(root, probe=doctor_probe or probe_tool_version)
        if fmt == "json":
            payload = {
                "doctor": [
                    {
                        "tool": row.tool,
                        "status": "ok" if row.version is not None else "missing",
                        "version": row.version,
                        "expected": row.expected,
                        "hint": row.hint,
                        "required": row.required,
                    }
                    for row in rows
                ]
            }
            print(json.dumps(payload), flush=True)
        else:
            print(
                format_doctor(
                    rows,
                    out_stream=sys.stdout,
                    color=zxcp_ci.color_enabled(environ, sys.stdout),
                ),
                flush=True,
            )
        required_ok = all(row.version is not None for row in rows if row.required)
        return zxcp_ci.EXIT_OK if required_ok else zxcp_ci.EXIT_ENV
    scopes, ids = args.only
    active_reporter = reporter or zxcp_ci.make_reporter(
        fmt, stdout=sys.stdout, stderr=sys.stderr, environ=environ, live=not args.verbose
    )

    jvm_first = False
    reasons: dict[str, str] = {}
    changed_path_set: set[str] | None = None
    changed_mode = args.changed or args.plan
    if changed_mode:
        changed_set, changed_notes, jvm_first, changed_path_set = changed_scopes(
            root, explicit_base=args.base, environ=environ
        )
        for note in changed_notes:
            active_reporter.note(note)
        scopes = tuple(scope for scope in scopes if scope in changed_set)
        if ids:
            ids = tuple(i for i in ids if i.split(":", 1)[0] in changed_set)
        for scope in scopes:
            reasons[scope] = "changed files"
        if jvm_first:
            reasons["jvm"] = "bridge input changed; runs before rust"

    force_python = (
        (bool(ids) and all(i.startswith("python:") for i in ids))
        or any(i in ("python:ruff-format", "python:ruff-check") for i in ids)
        or args.quick
        or args.fix
    )
    python_changed = False
    python_selected = "python" in scopes or any(i.startswith("python:") for i in ids)
    if python_selected and not force_python:
        if changed_mode:
            python_changed = changed_path_set is None or any(
                _is_python_check_file(path) for path in changed_path_set
            )
        else:
            changed, _used_base, notes = changed_python_scripts(
                root, explicit_base=args.base, environ=environ
            )
            for note in notes:
                active_reporter.note(note)
            python_changed = bool(changed)
    ctx = Ctx(python_changed=python_changed, force_python=force_python)
    steps = _selected_steps(root, ctx, scopes, ids, jvm_first=jvm_first)
    if args.quick:
        steps = [step for step in steps if step.id in QUICK_STEP_IDS]
        for step in steps:
            reasons.setdefault(step.id.split(":", 1)[0], "quick profile")

    if args.list or args.plan:
        _print_plan(steps, reasons, fmt)
        return zxcp_ci.EXIT_OK

    if not steps:
        if changed_mode:
            detail = "--changed selected no scopes (clean tree, or base is HEAD)"
        else:
            detail = "the --quick/--only combination selected no steps"
        print(f"error: no steps selected: {detail}", file=sys.stderr, flush=True)
        return zxcp_ci.EXIT_USAGE

    missing = zxcp_ci.preflight(steps, which=which)
    if missing:
        for tool in missing:
            print(
                f"error: missing required tool: {tool.name} "
                f"(needed by {', '.join(tool.step_ids)}); {tool.hint}",
                file=sys.stderr,
                flush=True,
            )
        return zxcp_ci.EXIT_ENV

    effective_jobs = 1 if args.serial else args.jobs
    if args.verbose and effective_jobs > 1:
        active_reporter.note("note: --verbose forces serial execution")
        effective_jobs = 1
    active_runner = runner or zxcp_ci.SubprocessRunner(verbose=args.verbose)
    active_log_dir = log_dir if log_dir is not None else zxcp_ci.default_log_dir(root)
    fix_before = (
        {path: _file_fingerprint(root / path) for path in _working_tree_paths(root)}
        if args.fix
        else {}
    )
    fix_started = time.monotonic()
    results, code = zxcp_ci.run_steps(
        steps,
        active_runner,
        active_reporter,
        keep_going=args.keep_going,
        log_dir=active_log_dir,
        fix=args.fix,
        timeout=args.timeout,
        jobs=effective_jobs,
        before=("jvm", "rust") if jvm_first else None,
        emit_summary=not args.fix,
    )
    if args.fix:
        fixed_files = _fixed_files(root, fix_before)
        if fixed_files:
            active_reporter.fixed_files(fixed_files)
        active_reporter.summary(results, time.monotonic() - fix_started)
    if any(
        result.step.id == "workflow:actionlint" and result.skip_reason == ACTIONLINT_MISSING_REASON
        for result in results
    ):
        active_reporter.note(ACTIONLINT_INSTALL_HINT)
    return code


if __name__ == "__main__":
    sys.exit(main())
