use std::ffi::OsString;

use clap::Parser;
use mna::cli::{run_cli, Cli};

fn main() {
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    if let Some(code) = mna::tools::dispatch_argv0(&raw_args) {
        std::process::exit(code);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to initialize async runtime: {err}");
            std::process::exit(1);
        }
    };

    let cli = Cli::parse_from(raw_args);
    match runtime.block_on(run_cli(cli)) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("error: {err:#}");
            std::process::exit(1);
        }
    }
}
