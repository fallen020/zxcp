// SPDX-License-Identifier: GPL-3.0-or-later

//! The `zxcp` executable.

use std::io::IsTerminal;

use clap::{ColorChoice, CommandFactory, FromArgMatches};
use zxcp_cli::{Cli, run, tracing_level};
use zxcp_core::EXIT_ERROR;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let choice = color_choice(
        std::env::args_os().any(|argument| argument == "--no-color"),
        no_color_from_env(std::env::var("NO_COLOR").ok().as_deref()),
        std::io::stdout().is_terminal(),
    );
    let command = Cli::command().color(choice);
    let matches = command.get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    tracing_subscriber::fmt()
        .with_max_level(tracing_level(cli.quiet, cli.verbose))
        .with_writer(std::io::stderr)
        .init();
    std::process::ExitCode::from(exit_code(run(cli).await))
}

fn color_choice(no_color_flag: bool, no_color_env: bool, stdout_is_tty: bool) -> ColorChoice {
    if no_color_flag || no_color_env || !stdout_is_tty {
        ColorChoice::Never
    } else {
        ColorChoice::Auto
    }
}

fn no_color_from_env(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn exit_code(code: i32) -> u8 {
    match u8::try_from(code) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("zxcp: invalid exit code {code}: {error}");
            u8::try_from(EXIT_ERROR).expect("documented exit code")
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::ColorChoice;

    use zxcp_core::{EXIT_BRIDGE_UNAVAILABLE, EXIT_ERROR, EXIT_SUCCESS};

    use super::{color_choice, exit_code, no_color_from_env};

    #[test]
    fn documented_exit_codes_are_kept() {
        for code in EXIT_SUCCESS..=EXIT_BRIDGE_UNAVAILABLE {
            assert_eq!(
                exit_code(code),
                u8::try_from(code).expect("documented code")
            );
        }
    }

    #[test]
    fn an_out_of_range_exit_code_reports_a_general_error() {
        let expected = u8::try_from(EXIT_ERROR).expect("documented exit code");
        assert_eq!(exit_code(-1), expected);
        assert_eq!(exit_code(256), expected);
    }

    #[test]
    fn color_is_automatic_only_on_a_terminal_without_a_disable_request() {
        assert_eq!(color_choice(false, false, true), ColorChoice::Auto);
    }

    #[test]
    fn color_is_disabled_for_a_piped_stdout() {
        assert_eq!(color_choice(false, false, false), ColorChoice::Never);
    }

    #[test]
    fn color_is_disabled_by_the_environment() {
        assert_eq!(color_choice(false, true, true), ColorChoice::Never);
    }

    #[test]
    fn color_is_disabled_by_the_flag() {
        assert_eq!(color_choice(true, false, true), ColorChoice::Never);
    }

    #[test]
    fn an_empty_no_color_value_does_not_disable_color() {
        assert!(!no_color_from_env(None));
        assert!(!no_color_from_env(Some("")));
        assert!(no_color_from_env(Some("1")));
    }
}
