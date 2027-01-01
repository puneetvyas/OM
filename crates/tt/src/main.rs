use clap::Parser;
use std::io;
use tt::{execute_cli, Cli};

fn main() {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(err) => {
            let is_help_or_version = matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            let _ = err.print();
            if is_help_or_version {
                std::process::exit(0);
            } else {
                std::process::exit(i32::from(om_core::exit_codes::INVALID_INPUT));
            }
        }
    };

    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let code = execute_cli(cli, &mut stdout, &mut stderr);
    std::process::exit(i32::from(code));
}
