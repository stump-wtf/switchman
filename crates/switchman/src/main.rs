mod config;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

#[derive(Parser)]
#[command(name = "switchman", version, about)]
struct Cli {
    /// Path to a TOML config file. Without it, configuration comes from
    /// environment variables and defaults alone.
    #[arg(short, long, env = config::CONFIG_PATH_ENV, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Resolve the configuration, print it as TOML and exit.
    #[arg(long)]
    check_config: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match config::load(cli.config.as_ref()) {
        Ok(config) => {
            if cli.check_config {
                match toml::to_string_pretty(&config) {
                    Ok(text) => println!("{text}"),
                    Err(err) => {
                        eprintln!("switchman: could not render config: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("switchman: invalid configuration\n{err}");
            ExitCode::FAILURE
        }
    }
}
