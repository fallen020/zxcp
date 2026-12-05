// SPDX-License-Identifier: GPL-3.0-or-later

//! Generates the manual page from a full mirror of the public command tree.

use std::{env, fs, path::PathBuf};

use clap::{Arg, ArgAction, Command};

fn main() {
    let Some(directory) = env::var_os("OUT_DIR") else {
        eprintln!("zxcp: OUT_DIR is not set; Cargo must run this build script");
        std::process::exit(1);
    };
    let mut roff = Vec::new();
    if let Err(error) = clap_mangen::Man::new(command_tree()).render(&mut roff) {
        eprintln!("zxcp: cannot render manual page: {error}");
        std::process::exit(1);
    }
    if let Err(error) = fs::write(PathBuf::from(directory).join("zxcp.1"), roff) {
        eprintln!("zxcp: cannot write manual page: {error}");
        std::process::exit(1);
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/lib.rs");
}

fn global_args() -> [Arg; 8] {
    [
        Arg::new("json")
            .long("json")
            .global(true)
            .action(ArgAction::SetTrue)
            .help("Print results as JSON"),
        Arg::new("data_dir")
            .long("data-dir")
            .global(true)
            .value_name("DIR")
            .help("Directory that holds configuration, state, and managed runtimes"),
        Arg::new("yes")
            .long("yes")
            .global(true)
            .action(ArgAction::SetTrue)
            .help("Approve all prompts without asking"),
        Arg::new("quiet")
            .short('q')
            .long("quiet")
            .global(true)
            .action(ArgAction::SetTrue)
            .help("Print only essential messages"),
        Arg::new("verbose")
            .short('v')
            .long("verbose")
            .global(true)
            .action(ArgAction::Count)
            .help("Increase tracing verbosity; repeat up to three times"),
        Arg::new("no_color")
            .long("no-color")
            .global(true)
            .action(ArgAction::SetTrue)
            .help("Disable colored output"),
        Arg::new("no_progress")
            .long("no-progress")
            .global(true)
            .action(ArgAction::SetTrue)
            .help("Suppress progress notices"),
        Arg::new("config")
            .long("config")
            .global(true)
            .value_name("FILE")
            .help("Read settings from this JSON file"),
    ]
}

fn source_selector() -> Arg {
    Arg::new("source")
        .long("source")
        .value_name("SOURCE")
        .help("Source id or name, needed when the URL is ambiguous")
}

fn command_tree() -> Command {
    Command::new("zxcp")
        .version(env!("CARGO_PKG_VERSION"))
        .about("CLI downloader for comics")
        .subcommand_required(true)
        .args(global_args())
        .subcommands([
            Command::new("handshake").about("Check that the source runtime is available"),
            Command::new("repo")
                .about("Manage configured repositories")
                .subcommand(
                    Command::new("add")
                        .about("Add a repository by index URL or by base URL")
                        .arg(
                            Arg::new("url").value_name("URL").help(
                                "Published index URL, or a base URL that publishes `index.pb`",
                            ),
                        ),
                )
                .subcommand(Command::new("list").about("List configured repositories"))
                .subcommand(
                    Command::new("update")
                        .about("Refetch the index of every configured repository"),
                )
                .subcommand(
                    Command::new("remove")
                        .about("Remove a configured repository")
                        .arg(
                            Arg::new("name")
                                .value_name("NAME")
                                .help("Name of the repository to remove"),
                        ),
                ),
            Command::new("ext")
                .about("Browse the extensions published by stored repositories")
                .subcommand(
                    Command::new("list").about("List every extension from the stored indexes"),
                )
                .subcommand(
                    Command::new("search")
                        .about("Find extensions by name or source name")
                        .arg(
                            Arg::new("query")
                                .value_name("QUERY")
                                .help("Text to match, ignoring case"),
                        ),
                )
                .subcommand(
                    Command::new("install")
                        .about("Download and verify the JAR artifact published for a package")
                        .arg(
                            Arg::new("package")
                                .value_name("PACKAGE")
                                .help("Package identifier from a stored index"),
                        ),
                )
                .subcommand(
                    Command::new("info")
                        .about("List the Sources provided by an installed Extension")
                        .arg(
                            Arg::new("package")
                                .value_name("PACKAGE")
                                .help("Package identifier of the installed Extension"),
                        ),
                )
                .subcommand(
                    Command::new("update")
                        .about("Replace an installed Extension with its published version")
                        .arg(
                            Arg::new("package")
                                .value_name("PACKAGE")
                                .help("Package identifier to update; omitted with `--all`"),
                        )
                        .arg(
                            Arg::new("all")
                                .long("all")
                                .action(ArgAction::SetTrue)
                                .help("Update every installed Extension"),
                        ),
                )
                .subcommand(
                    Command::new("remove")
                        .about("Remove an installed Extension and its JAR artifact")
                        .arg(
                            Arg::new("package")
                                .value_name("PACKAGE")
                                .help("Package identifier of the installed Extension"),
                        ),
                ),
            Command::new("manga")
                .about("Read the details and chapters of one series")
                .arg(
                    Arg::new("url")
                        .value_name("URL")
                        .help("Series URL published by a source"),
                )
                .arg(source_selector()),
            Command::new("download")
                .about("Download queued Chapters into CBZ archives")
                .arg(
                    Arg::new("url")
                        .value_name("URL")
                        .help("Chapter URL published by a source; omit to resume unfinished jobs"),
                )
                .arg(source_selector())
                .arg(
                    Arg::new("output")
                        .short('o')
                        .long("output")
                        .value_name("DIR")
                        .help("Directory that receives the source and series folders"),
                )
                .arg(
                    Arg::new("padding_width")
                        .long("padding-width")
                        .value_name("N")
                        .default_value("3")
                        .help("Minimum digit count of the chapter number's integer part"),
                )
                .arg(
                    Arg::new("retry_delays")
                        .long("retry-delays")
                        .value_name("S,S,S")
                        .default_value("2,4,8")
                        .help("Seconds to wait between page attempts, in order"),
                ),
            Command::new("search")
                .about("Search installed Sources for Series matching a query")
                .arg(
                    Arg::new("query")
                        .value_name("QUERY")
                        .help("Text to match in Series titles"),
                )
                .arg(source_selector())
                .arg(
                    Arg::new("filters")
                        .long("filter")
                        .value_name("NAME=VALUE")
                        .action(ArgAction::Append)
                        .help("Filter as `NAME=VALUE`; repeat for several filters"),
                ),
            Command::new("jre")
                .about("Manage a runtime installed by the CLI")
                .subcommand(
                    Command::new("install").about("Download and install a managed Java runtime"),
                )
                .subcommand(Command::new("list").about("Show the installed managed runtime"))
                .subcommand(Command::new("remove").about("Remove the installed managed runtime")),
            Command::new("completions")
                .about("Generate a shell completion script")
                .arg(
                    Arg::new("shell")
                        .value_name("SHELL")
                        .value_parser(["bash", "elvish", "fish", "powershell", "zsh"])
                        .help("Shell to generate a completion script for"),
                ),
        ])
}

#[cfg(test)]
mod tests {
    use super::command_tree;

    #[test]
    fn the_manual_tree_lists_every_command() {
        let command = command_tree();
        let names: Vec<_> = command
            .get_subcommands()
            .map(clap::Command::get_name)
            .collect();
        assert_eq!(
            names,
            [
                "handshake",
                "repo",
                "ext",
                "manga",
                "download",
                "search",
                "jre",
                "completions"
            ]
        );
    }

    #[test]
    fn the_manual_tree_describes_every_top_level_argument() {
        let command = command_tree();
        let options: Vec<_> = command.get_arguments().map(clap::Arg::get_id).collect();
        assert_eq!(
            options,
            [
                "json",
                "data_dir",
                "yes",
                "quiet",
                "verbose",
                "no_color",
                "no_progress",
                "config",
                "help",
                "version"
            ]
        );
    }
}
