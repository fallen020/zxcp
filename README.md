<div align="center">
  <img src="assets/logo/zxcp.svg" alt="ZXCP logo" width="180">

  <p>
    <a href="#requirements">Requirements</a> ·
    <a href="#build-from-source">Build from source</a> ·
    <a href="#quick-start">Quick start</a> ·
    <a href="#usage">Usage</a> ·
    <a href="#shell-completion">Shell completion</a> ·
    <a href="CONTRIBUTING.md">Contributing</a> ·
    <a href="#disclaimer">Disclaimer</a> ·
    <a href="#license">License</a>
  </p>
</div>

ZXCP is a headless, command-line comic downloader.

With ZXCP you can:

- Manage extensions: add repositories, then install, update, and remove signed extensions
- Search and browse: query any installed source and view series details and chapter lists
- Download to CBZ: save chapters as CBZ archives, with control over the output folder, filename padding, and retry delays
- Resume and script: pick up unfinished downloads and get JSON output for automation

Extensions are loaded through a local Java runtime, so ZXCP can use their sources without you running anything else.

> [!WARNING]
> ZXCP is under active development. It may contain bugs, incomplete features, and breaking changes between commits, so use it at your own risk.
>
> There are no prebuilt releases yet. For now, you need to [build it from source](#build-from-source).

## Supported platforms

Linux, macOS, and Windows on `x86_64` and `aarch64`.

> [!NOTE]
> Linux is the primary development and testing platform. macOS and Windows are tested in CI, but not as thoroughly, so some features may not work as expected there. Please [open an issue](https://github.com/fallen020/zxcp/issues) if you run into problems.

## Requirements

ZXCP has no built-in site support. Every source comes from an extension running on the Java runtime, so commands that start the bridge need Java 21 or newer: `zxcp handshake`, `zxcp search`, `zxcp manga`, `zxcp download`, `zxcp ext install`, `zxcp ext info`, `zxcp ext filters`, `zxcp ext preferences`, and `zxcp ext update` when it installs a newer version. `zxcp ext install` skips the bridge when that version is already installed. If no suitable Java is available, `zxcp jre install` installs a managed JRE 21.

ZXCP looks for Java in this order:

1. the `ZXCP_JAVA` environment variable
2. `JAVA_HOME`
3. the managed runtime installed by `zxcp jre install`
4. `PATH`

An unsuitable `ZXCP_JAVA` or `JAVA_HOME` is an error. It does not fall through to the next source. Unsuitable managed-runtime and `PATH` candidates are skipped.

When ZXCP stops a Java process on Unix, it signals the process group. Processes that start a new session are not reached. On Windows, ZXCP uses `taskkill /T`, which is best-effort and falls back to killing the direct child.

To build from source, you need:

- [Rust](https://www.rust-lang.org/tools/install) 1.89 or newer
- A [Java 21 JDK](https://adoptium.net/) (the Gradle toolchain targets 21)
- [Python](https://www.python.org/downloads/) 3.11 or newer

## Build from source

Build the bridge JAR first, then the CLI:

```sh
python3 scripts/build-bridge.py
cargo build --release --locked
```

On Windows, use `python` instead of `python3` if `python3` is not available.

The binary is written to `target/release/zxcp` (`target\release\zxcp.exe` on Windows).

## Quick start

```sh
# 1. Check that the source runtime works (run `zxcp jre install` first if no Java 21 or newer is available)
zxcp handshake

# 2. Add a repository and install an extension
zxcp repo add https://example.com/extensions/raw/repo/index.pb
zxcp ext search action
zxcp ext install com.example.extension

# 3. Find a series, inspect it, and download a chapter
zxcp search "series title" --source 123456789
zxcp manga https://example.com/series/1 --source 123456789
zxcp download https://example.com/chapter/1 --source 123456789 -o ./downloads
```

The URLs and IDs above are placeholders. Use your own repository, extension, and source values.

> [!TIP]
> ZXCP loads signed JAR extensions from repositories publishing a compatible v2 index (`index.pb`) with extension library 1.6 and a pinned signer fingerprint. APK-only extensions and other extension library versions are unsupported. `zxcp ext list` reports which available extensions are unsupported.

## Usage

### Global flags

| Flag | Description |
|---|---|
| `--json` | Print results as JSON. |
| `--data-dir <DIR>` | Directory for configuration, state, and managed runtimes. |
| `--config <FILE>` | Read a JSON file whose only setting is `data_dir`. An explicit `--data-dir` overrides it, and the file is still validated. |
| `--yes` | Approve all prompts automatically. |
| `--quiet` | Print only essential messages. |
| `--verbose` | Increase tracing verbosity. Repeat up to three times. |
| `--no-color` | Disable colored output. |
| `--no-progress` | Suppress progress notices (`download` only). |

### Commands

#### Repositories

| Command | Description |
|---|---|
| `zxcp repo add <URL>` | Add a repository by its index URL or base URL. |
| `zxcp repo list` | List configured repositories. |
| `zxcp repo update` | Refetch the stored repository indexes. |
| `zxcp repo remove <NAME>` | Remove a repository by name. |
| `zxcp repo remove --url <URL>` | Remove a repository by index URL or base URL. |
| `zxcp repo remove <NAME> --url <URL>` | Remove one repository when several share the same name. The name must match that repository. |

#### Extensions

| Command | Description |
|---|---|
| `zxcp ext list` | List extensions available in the stored indexes. |
| `zxcp ext search <QUERY>` | Find extensions whose name, or a source name, contains the query. Matching ignores case. |
| `zxcp ext install <PACKAGE>` | Download the published extension JAR and check its signer fingerprint against the repository pin. |
| `zxcp ext info <PACKAGE>` | List the sources an installed extension provides. |
| `zxcp ext filters <PACKAGE> [--source <SOURCE>]` | Show the filter definitions for a source. |
| `zxcp ext preferences <PACKAGE> [--source <SOURCE>]` | Show the preference screen for a source. |
| `zxcp ext update <PACKAGE>` or `zxcp ext update --all` | Update one installed extension, or all of them, to a newer published version. A changed signer is refused. |
| `zxcp ext remove <PACKAGE>` | Remove an installed extension. |

#### Searching and downloading

| Command | Description |
|---|---|
| `zxcp search <QUERY> [--source <SOURCE>] [--filter <NAME=VALUE>]` | Search installed sources for series. `--filter` can be repeated. |
| `zxcp manga <URL> [--source <SOURCE>]` | Show a series' details and chapter list. |
| `zxcp download [URL] [--source <SOURCE>] [-o <DIR>] [--padding-width <N>] [--retry-delays <S,S,S>]` | Download a chapter. With no URL, resume unfinished downloads. Output defaults to the current directory. `--padding-width` defaults to 3 and `--retry-delays` defaults to `2,4,8`. |

#### Runtime and tooling

| Command | Description |
|---|---|
| `zxcp handshake` | Check that the source runtime is available. |
| `zxcp jre install` | Download and install a managed JRE 21. |
| `zxcp jre list` | Show the installed managed runtime. |
| `zxcp jre remove` | Remove the managed runtime. |
| `zxcp completions <SHELL>` | Generate a shell completion script (`bash`, `elvish`, `fish`, `powershell`, `zsh`). |

### More examples

A `--source` selector can be a source ID or name, or `PACKAGE:SOURCE_ID` for a source from an installed extension package. Name matching ignores case, and an exact ID match wins over a name match. For `ext filters` and `ext preferences`, `--source` is an ID or name within that extension.

```sh
zxcp search "series title" --source 123456789
zxcp search "series title" --source com.example.extension:123456789
```

### Output and scripting

With `--json`, each command writes one compact JSON object to stdout. Human-readable output, warnings, prompts, progress, and tracing go to stderr, so you can pipe stdout into other tools. `completions` still writes a shell script to stdout, and `--help`, `--version`, and argument errors bypass `--json`.

```sh
zxcp --json repo list
```

## Shell completion

Generate a completion script with `zxcp completions <SHELL>`, then place it where your shell loads completions, such as a directory on zsh's `$fpath` or fish's completions directory. Run `zxcp completions --help` to see the supported shells.

```sh
# Bash
zxcp completions bash > zxcp.bash

# Zsh
zxcp completions zsh > _zxcp

# Fish
zxcp completions fish > zxcp.fish
```

## Contributing

Contributions are welcome, whether that's bug reports, fixes, documentation, or new ideas. Please read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.

## Disclaimer

ZXCP is independent software. It is not affiliated with, endorsed by, or officially associated with any third-party project, repository, extension, or source.

ZXCP does not host content, and it does not distribute, endorse, or encourage downloading pirated or unauthorized copyrighted material. It is a tool for accessing content through third-party sources that you choose to configure. The project makes no claims about the legality of any third-party source, repository, extension, or content. You are responsible for how you use the software and for complying with applicable law.

> [!NOTE]
> This project is developed with the assistance of AI.

## License

ZXCP is licensed under the GNU General Public License, version 3 or (at your option) any later version. See [LICENSE](LICENSE).
