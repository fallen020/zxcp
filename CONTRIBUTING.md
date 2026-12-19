# Contributing

By contributing, you agree that your contribution is licensed under the project's GPL-3.0-or-later license.

Please read and follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Reporting issues and pull requests

To report a bug or suggest a feature, [open an issue](https://github.com/fallen020/zxcp/issues/new/choose).

To propose a change, [open a pull request](https://github.com/fallen020/zxcp/compare).

## Development setup

Install these tools first:

- Rust 1.89+ ([Install Rust](https://rust-lang.org/tools/install/)).
- Java 21 ([Adoptium Temurin 21](https://adoptium.net/temurin/releases/?version=21)).
- Python 3.11+ ([Python downloads](https://www.python.org/downloads/)).
- [`uv`](https://docs.astral.sh/uv/), which runs the pinned Ruff from `scripts/pyproject.toml` during the gate.

Detekt 1.23.8 fails on JDK 25, so the JVM gate runs on Java 21. The Kotlin host uses the committed Gradle wrapper in `bridge-jvm/`, so no system Gradle install is needed.

The workflow lint uses `actionlint` from your `PATH`. If it is not installed, the workflow step is skipped with an install hint (exit stays green); CI installs a pinned, checksum-verified 1.7.12 build instead. Install locally from https://github.com/rhysd/actionlint/releases.

Build the bridge JAR before running a build or tests that need it:

```sh
python3 scripts/build-bridge.py
```

## Project layout

The code lives in five crates under `crates/`:

| Crate | Responsibility |
|---|---|
| `zxcp-core` | Protocol version, supported extension library versions, exit codes, and the file sync helpers shared by extension install and download publication. Path sanitizing lives in `zxcp-download`, and config resolution lives in `zxcp-cli`. |
| `zxcp-bridge` | Java runtime discovery, bridge process supervision, and the JSON-RPC client. |
| `zxcp-ext` | Repository indexes, extension install and update, trust, and SQLite storage. |
| `zxcp-download` | Download queue, page pipeline, CBZ output, and metadata files. |
| `zxcp-cli` | Command-line interface and the `zxcp` binary. |

The Kotlin host for the extension bridge is the Gradle project in `bridge-jvm/`. It includes the `:api` and `:standins` modules.

## Coding standards

### Rust

- Format Rust code with `rustfmt`. Keep the workspace `rustfmt.toml` settings.
- Do not use unsafe Rust. The workspace lints in `Cargo.toml` forbid it.
- Keep Clippy clean with warnings denied for workspace targets and features, as enforced by `scripts/check.py`.
- Keep workspace crates on the configured Rust edition and license declared in `Cargo.toml`.
- Add the `SPDX-License-Identifier: GPL-3.0-or-later` header to new Rust source files.

### Python

- Keep Python scripts under `scripts/` compatible with the settings in `scripts/pyproject.toml`.
- Keep Ruff format and lint checks passing as run by `scripts/check.py`.

### Kotlin and Gradle

- Follow the official [Kotlin coding conventions](https://kotlinlang.org/docs/coding-conventions.html).
- Use the committed Gradle wrapper in `bridge-jvm/` (`gradlew` / `gradlew.bat`).
- Keep the Kotlin/Gradle project aligned with the pinned versions and settings in the Gradle build files and wrapper properties.
- Keep `ktlintCheck` and `detekt` passing. Detekt settings live in `bridge-jvm/config/detekt/detekt.yml`.
- Keep repository declarations centralized in `bridge-jvm/settings.gradle.kts`.

## Testing your changes

Run the full local gate before opening a pull request:

```sh
python3 scripts/check.py
```

The script runs the scopes in this order:

- Python. Ruff format and lint run when a Python check file changed (a direct `scripts/*.py` file, a module under `scripts/tests/`, `scripts/pyproject.toml`, `scripts/uv.lock`, or `scripts/.gitignore`). The unit tests in `scripts/tests/` run whenever the python scope runs.
- Rust. `cargo fmt --check`, Clippy with warnings denied, `cargo test`, and `cargo doc`.
- JVM. `ktlintCheck`, `detekt`, `check`, and `bridgeJar` in one Gradle call.
- Workflow. `actionlint` over `.github/workflows/*.yml` and `*.yaml`.

A failing step stops the run. The default run includes every scope, workflow linting included. Use `--only` to run a subset in the same order.

## Running checks

`scripts/check.py` accepts scopes (`python`, `rust`, `jvm`, `workflow`) or individual step ids (`python:ruff-check`, `rust:clippy`, `jvm:gradle`, and so on) in `--only`. A unique prefix or substring of at least three characters also works, so `--only clippy` runs the Clippy step. Useful options:

- `--quick` runs only Ruff format and lint, `cargo fmt`, Clippy, and actionlint.
- `--fix` applies formatting (Ruff format and `cargo fmt`) instead of only checking, and lists the files it changed.
- `--changed` runs only the scopes whose inputs changed since the base ref (`--base`/`--since <ref>` sets that ref; without `--changed` or `--plan` it only affects Python change detection). A change under `bridge-jvm/` or to `scripts/build-bridge.py` also runs the JVM step before the Rust steps, because the Rust build embeds the bridge JAR. A run that selects zero steps is a usage error; `--list` and `--plan` still print the empty selection and exit 0.
- `--keep-going` runs the remaining steps after a failure. `-v` streams full command output live. `--format` takes `pretty`, `plain`, `json`, or `github` (JSON Lines go to stdout, human text to stderr).
- `--list` prints the steps that would run without running them; add `--format json` for machine-readable output. Per-step logs land in `target/zxcp-check/`.
- `--doctor` prints installed tool versions against what the gates expect. `--jobs N` runs scope lanes in parallel (steps stay serial within a lane); `--timeout <secs>` bounds each step.

Exit codes are `0` (pass), `1` (a gate step failed), `2` (usage error), and `3` (environment failure, such as a missing tool). Step summaries always show the real child exit code.

Optional local hook (not installed by the scripts): point `.git/hooks/pre-commit` at `python3 scripts/check.py --quick --changed` to run the quick changed-scopes gate before committing. That command exits 2 when the changed files select no quick steps, for example a docs-only change. `ZXCP_SKIP_HOOKS` is honored only if your hook checks it: set `ZXCP_SKIP_HOOKS=1` in the hook to bypass it (the scripts do not install or read it).

For more gate options, run:

```sh
python3 scripts/check.py --help
```

## Development workflow

Run `python3 scripts/check.py` before opening a pull request; it runs the steps in scope order, skipping the Python Ruff steps when no Python check files changed and skipping workflow lint when `actionlint` is not on `PATH`. See [Testing your changes](#testing-your-changes) and [Running checks](#running-checks).

- Open a pull request for your change and link any related GitHub issue.
- Keep each change focused on one problem.
- Update documentation and tests in the same change when behavior changes.

## Commits

- Use [Conventional Commits](https://www.conventionalcommits.org/) subjects.
- Keep source comments and CLI text in neutral product language.

## License

This project is licensed under GPL-3.0-or-later. New source files should include `SPDX-License-Identifier: GPL-3.0-or-later`.
