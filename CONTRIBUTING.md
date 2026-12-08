# Contributing

Thanks for taking the time to contribute! Every thoughtful bug report, documentation improvement, and code change makes this project better.

By contributing, you agree that your contribution is licensed under the project's GPL-3.0-or-later license.

Please read and follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Development setup

You need a Rust toolchain, a Java 21 JDK, and Python 3.11 or newer. The Kotlin host uses the committed Gradle wrapper in `bridge-jvm/`.

Build the bridge JAR before running a build or tests that need it:

```sh
python3 scripts/build-bridge.py
```

## Project layout

The code lives in five crates under `crates/`:

| Crate | Responsibility |
|---|---|
| `zxcp-core` | Domain types, path sanitizing, config, and shared errors. |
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

The script runs Rust format, Clippy, tests, and `cargo doc`, then Kotlin/Gradle `ktlintCheck`, `detekt`, `test`, and `build`, then Python Ruff checks when script changes are detected. Workflow YAML files are linted when the `workflow` scope is selected.

For more gate options, run:

```sh
python3 scripts/check.py --help
```

## Development workflow

- Open a pull request for your change and link any related GitHub issue.
- Keep each change focused on one problem.
- Update documentation and tests in the same change when behavior changes.

## Commits

- Use [Conventional Commits](https://www.conventionalcommits.org/) subjects.
- Keep source comments and CLI text in neutral product language.

## License

This project is licensed under GPL-3.0-or-later. New source files should include `SPDX-License-Identifier: GPL-3.0-or-later`.
