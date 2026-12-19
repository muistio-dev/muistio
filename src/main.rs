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
        // The reader went away (`muistio search x | head`): not an error.
        Err(err) if muistio::commands::is_broken_pipe(&err) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("muistio: {err:#}");
            ExitCode::FAILURE
        }
    }
}
