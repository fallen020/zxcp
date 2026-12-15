// SPDX-License-Identifier: GPL-3.0-or-later

//! The `zxcp` executable.

use std::io::IsTerminal;

use clap::{ColorChoice, CommandFactory, FromArgMatches};
use zxcp_bridge::CHILD_SHUTDOWN_TIMEOUT;
use zxcp_cli::{Cli, run, tracing_level};
use zxcp_core::EXIT_ERROR;

/// Exit code when the user interrupts with Ctrl+C: 128 + SIGINT (2), the
/// conventional shell code for a process ended by Ctrl+C.
const INTERRUPTED_EXIT_CODE: i32 = 130;

fn main() -> std::process::ExitCode {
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
    // The runtime is shut down explicitly so bridge reaping tasks spawned
    // by transport drops finish (child exit plus JAR removal) before exit.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("zxcp: cannot start runtime: {error}");
            return std::process::ExitCode::from(exit_code(EXIT_ERROR));
        }
    };
    // Bridge and probe children run in their own process groups, so the
    // terminal's Ctrl+C no longer reaches them. A first Ctrl+C therefore
    // terminates their groups while their owners are still alive, aborts
    // the run, and reaping confirms the exits within its usual bound. A
    // further Ctrl+C during that wait exits without waiting for it.
    // Termination runs via `spawn_blocking` (Windows `taskkill` blocks; see
    // `terminate_child_groups`).
    let (code, exit_without_waiting) = runtime.block_on(async {
        let mut run_task = tokio::spawn(run(cli));
        let mut second_press: Option<
            std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>>,
        > = None;
        let mut second_press_fired = false;
        let mut code = tokio::select! {
            joined = &mut run_task => join_run(joined),
            signal = tokio::signal::ctrl_c() => match signal {
                Ok(()) => {
                    let mut press = Box::pin(tokio::signal::ctrl_c());
                    match tokio::time::timeout(std::time::Duration::ZERO, press.as_mut()).await {
                        Ok(Ok(())) => {
                            second_press_fired = true;
                        }
                        Ok(Err(_)) => {
                            // Signals unsupported: leave the listener unset
                            // so the reap wait falls back to awaiting reaps.
                        }
                        Err(_) => {
                            second_press = Some(press);
                        }
                    }
                    let _ =
                        tokio::task::spawn_blocking(zxcp_bridge::terminate_child_groups).await;
                    run_task.abort();
                    INTERRUPTED_EXIT_CODE
                }
                Err(_) => join_run((&mut run_task).await),
            },
        };
        let mut exit_without_waiting = second_press_fired;
        if !second_press_fired {
            let mut second_press = match second_press {
                Some(press) => press,
                None => Box::pin(tokio::signal::ctrl_c()),
            };
            let reaps = zxcp_bridge::wait_for_reaps();
            tokio::pin!(reaps);
            tokio::select! {
                _ = &mut reaps => {}
                signal = &mut second_press => match signal {
                    Ok(()) => {
                        let _ =
                            tokio::task::spawn_blocking(zxcp_bridge::terminate_child_groups).await;
                        exit_without_waiting = true;
                        code = INTERRUPTED_EXIT_CODE;
                    }
                    Err(_) => {
                        reaps.await;
                    }
                },
            }
        }
        (code, exit_without_waiting)
    });
    if exit_without_waiting {
        // Exiting without waiting trades reaping for an immediate exit:
        // reap tasks are dropped with the runtime, so the temporary JAR
        // directories they own can be left behind (unique names; nothing
        // locks them and a later run does not reuse them).
        runtime.shutdown_background();
    } else {
        runtime.shutdown_timeout(CHILD_SHUTDOWN_TIMEOUT);
    }
    std::process::ExitCode::from(exit_code(code))
}

fn join_run(joined: Result<i32, tokio::task::JoinError>) -> i32 {
    match joined {
        Ok(code) => code,
        Err(error) => {
            eprintln!("zxcp: command did not complete: {error}");
            EXIT_ERROR
        }
    }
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
            EXIT_ERROR.cast_unsigned() as u8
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
