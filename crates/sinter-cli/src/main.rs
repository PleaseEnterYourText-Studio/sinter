//! `sinter` binary entry point: argument parsing and exit codes only.

use std::process::ExitCode;

use sinter_cli::{Invocation, USAGE, parse_args, report_json, run};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match parse_args(args) {
        Ok(Invocation::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Invocation::Run(run_args)) => match run(&run_args) {
            Ok(report) => {
                if run_args.metrics {
                    println!("{}", report_json(&report));
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("error: {error}");
            eprintln!();
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
