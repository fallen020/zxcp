# SPDX-License-Identifier: GPL-3.0-or-later

"""Shared test helpers: script loader and a configurable fake runner."""

from __future__ import annotations

import importlib.util
import sys
import time
from pathlib import Path
from types import ModuleType

import zxcp_ci


def load_script(module_name: str, filename: str) -> ModuleType:
    """Load a hyphenated script in ``scripts/`` as a module.

    The scripts directory is inserted into ``sys.path`` first so the
    script's sibling imports (``zxcp_ci``, ``actionlint_tool``) work
    under every supported invocation.

    Args:
        module_name: Name to register the module under.
        filename: Script file name inside ``scripts/``.

    Returns:
        The loaded module.

    Raises:
        RuntimeError: If the script cannot be loaded.
    """
    path = Path(__file__).resolve().parent.parent / filename
    spec = importlib.util.spec_from_file_location(module_name, path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load script {filename}: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    scripts_dir = str(path.parent)
    if scripts_dir not in sys.path:
        sys.path.insert(0, scripts_dir)
    spec.loader.exec_module(module)
    return module


class FakeRunner:
    """Runner returning canned results by step id.

    Skip/environment classification is owned by ``run_steps``, so this
    fake only ever sees runnable steps.
    """

    def __init__(
        self,
        exits: dict[str, int] | None = None,
        *,
        default: int = 0,
        outputs: dict[str, str] | None = None,
        delays: dict[str, float] | None = None,
        statuses: dict[str, str] | None = None,
    ) -> None:
        """Create a fake runner.

        Args:
            exits: Map from step id to child exit code.
            default: Exit code for unmapped steps.
            outputs: Map from step id to captured output text.
            delays: Map from step id to seconds to sleep.
            statuses: Map from step id to a status override.
        """
        self.exits = exits or {}
        self.default = default
        self.outputs = outputs or {}
        self.delays = delays or {}
        self.statuses = statuses or {}
        self.steps: list[zxcp_ci.Step] = []
        self.fix_seen: list[bool] = []
        self.timeouts: list[float | None] = []

    def run(
        self,
        step: zxcp_ci.Step,
        *,
        fix: bool = False,
        timeout: float | None = None,
        on_tick: object = None,
    ) -> zxcp_ci.StepResult:
        """Return a canned result for a step.

        Args:
            step: Step to (not) run.
            fix: Fix mode flag to record.
            timeout: Timeout flag to record.

        Returns:
            A StepResult with the canned exit code.
        """
        self.steps.append(step)
        self.fix_seen.append(fix)
        self.timeouts.append(timeout)
        delay = self.delays.get(step.id, 0.0)
        if delay:
            time.sleep(delay)
        code = self.exits.get(step.id, self.default)
        status = self.statuses.get(step.id) or ("pass" if code == 0 else "fail")
        return zxcp_ci.StepResult(
            step=step,
            status=status,
            exit_code=code,
            seconds=0.01,
            output=self.outputs.get(step.id, ""),
        )
