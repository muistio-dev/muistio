use std::process::ExitCode;

use clap::Parser;
use muistio::cli::Cli;

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Not `stdout().lock()`: holding the lock for the whole run deadlocks the
    // MCP server, whose async stdout writes go through the same lock from
    // another thread. `Stdout` locks per write.
    match muistio::commands::run(cli, &mut std::io::stdout()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("muistio: {err:#}");
            ExitCode::FAILURE
        }
    }
}
