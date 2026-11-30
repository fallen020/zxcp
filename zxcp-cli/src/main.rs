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
    std::process::ExitCode::from(run(cli).await as u8)
}
