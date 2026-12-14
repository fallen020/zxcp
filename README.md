<div align="center">
  <img src="assets/logo/zxcp.svg" alt="ZXCP logo" width="180">

  <p>
    <a href="#build-from-source">Build from source</a> ·
    <a href="#usage">Usage</a> ·
    <a href="#shell-completion">Shell completion</a> ·
    <a href="CONTRIBUTING.md">Contributing</a> ·
    <a href="#disclaimer">Disclaimer</a> ·
    <a href="#license">License</a>
  </p>
</div>

# ZXCP

ZXCP is a headless downloader for comics with no reader and no library UI. It manages repositories, installs signed extensions, loads their sources through a local runtime, and downloads chapters into CBZ archives.

## Supported platforms

Linux, macOS, and Windows.

## Requirements

- **Java 21** is needed for commands that use the source runtime, including `zxcp handshake`, `zxcp search`, `zxcp manga`, and `zxcp download`. You can install a managed runtime with `zxcp jre install`. Java resolution order is `ZXCP_JAVA`, then `JAVA_HOME`, then a managed runtime, then `PATH`. When ZXCP stops a Java process it also stops processes the Java launcher started; a launcher that starts a detached process of its own is outside that bound.
- **Building from source** needs [Rust](https://www.rust-lang.org/tools/install) 1.89 or newer, a [Java 21 JDK](https://adoptium.net/), and [Python](https://www.python.org/downloads/) 3.11 or newer.

## Build from source

ZXCP is still in development. Building from source is the current path for developers who want to run it.

Build the bridge JAR, then build the CLI:

```sh
python3 scripts/build-bridge.py
cargo build --release --locked
```

The binary is `target/release/zxcp` (`target/release/zxcp.exe` on Windows).

## Shell completion

Generate a completion script with `zxcp completions <SHELL>` and load it in your shell's completion setup.

Bash:

```sh
zxcp completions bash > zxcp.bash
```

Zsh:

```sh
zxcp completions zsh > _zxcp
```

Fish:

```sh
zxcp completions fish > zxcp.fish
```

Copy the generated file into the directory your shell reads for completions (for example, a directory on zsh's `$fpath` or fish's completions directory). Run `zxcp completions --help` to see the supported shells.

## Usage

### Global flags

- `--json` prints results as JSON.
- `--data-dir <DIR>` selects the directory for configuration, state, and managed runtimes.
- `--yes` approves prompts without asking.
- `--quiet` prints only essential messages.
- `--verbose` increases tracing verbosity; repeat up to three times.
- `--no-color` disables colored output.
- `--no-progress` suppresses progress notices.
- `--config <FILE>` reads settings from a JSON file.

### Commands

| Command | Purpose |
|---|---|
| `zxcp handshake` | Check that the source runtime is available. |
| `zxcp repo add <URL>` | Add a repository by index URL or base URL. |
| `zxcp repo list` | List configured repositories. |
| `zxcp repo update` | Refetch stored repository indexes. |
| `zxcp repo remove <NAME>` or `zxcp repo remove --url <INDEX_URL>` | Remove a configured repository. |
| `zxcp repo remove <NAME> --url <INDEX_URL>` | Remove one repository when names are duplicated. |
| `zxcp ext list` | List extensions from stored indexes. |
| `zxcp ext search <QUERY>` | Find extensions by name or source name. |
| `zxcp ext install <PACKAGE>` | Download and verify an extension JAR artifact. |
| `zxcp ext info <PACKAGE>` | List sources provided by an installed extension. |
| `zxcp ext filters <PACKAGE> [--source <SOURCE>]` | Show one source's filter definitions. |
| `zxcp ext preferences <PACKAGE> [--source <SOURCE>]` | Show one source's preference screen. |
| `zxcp ext update [PACKAGE] [--all]` | Update one installed extension or all installed extensions. |
| `zxcp ext remove <PACKAGE>` | Remove an installed extension. |
| `zxcp search <QUERY> [--source <SOURCE>] [--filter <NAME=VALUE>]` | Search installed sources for series. |
| `zxcp manga <URL> [--source <SOURCE>]` | Show series details and chapters. |
| `zxcp download [URL] [--source <SOURCE>] [-o <DIR>] [--padding-width <N>] [--retry-delays <S,S,S>]` | Download a chapter or resume unfinished jobs. |
| `zxcp jre install` | Download and install a managed Java runtime. |
| `zxcp jre list` | Show the installed managed runtime. |
| `zxcp jre remove` | Remove the installed managed runtime. |
| `zxcp completions <SHELL>` | Generate a shell completion script (`bash`, `elvish`, `fish`, `powershell`, `zsh`). |

### Examples

```sh
zxcp repo add https://example.invalid/index.pb
zxcp ext search action
zxcp ext install com.example.extension
zxcp search "series title" --source 123456789
zxcp search "series title" --source com.example.extension:123456789
zxcp manga https://example.invalid/series/1 --source 123456789
zxcp download https://example.invalid/chapter/1 --source 123456789 -o ./downloads
zxcp --json repo list
```

When `--json` is set, command results go to stdout. Human output and progress go to stderr.

## Disclaimer

ZXCP is independent software. It is not affiliated with, not endorsed by, and not officially associated with any third-party project, repository, extension, or source.

ZXCP does not host content. It does not distribute, endorse, or encourage downloading pirated or unauthorized copyrighted content. The software provides a tool for accessing content through third-party sources that a user chooses to configure. This project makes no claim about the legality of any third-party Source, repository, extension, or content. You are responsible for how you use the software and for complying with applicable law.

The project is written with the assistance of AI.

## License

This project is licensed under the GNU General Public License, version 3 or (at your option) any later version. See [LICENSE](LICENSE).
