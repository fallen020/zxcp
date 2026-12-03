// SPDX-License-Identifier: GPL-3.0-or-later

//! The `zxcp` executable.

use clap::Parser;
use zxcp_cli::{Cli, run};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    std::process::ExitCode::from(exit_code(run(cli).await))
}

fn exit_code(code: i32) -> u8 {
    match u8::try_from(code) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("zxcp: invalid exit code {code}: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::exit_code;

    #[test]
    fn documented_exit_codes_are_kept() {
        for code in 0..=5 {
            assert_eq!(
                exit_code(code),
                u8::try_from(code).expect("documented code")
            );
        }
    }

    #[test]
    fn an_out_of_range_exit_code_reports_a_general_error() {
        assert_eq!(exit_code(-1), 1);
        assert_eq!(exit_code(256), 1);
    }
}
