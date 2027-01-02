//! `sinter` binary entry point: argument parsing and exit codes only.

use std::process::ExitCode;

use sinter_cli::{Invocation, USAGE, parse_args_os, report_json, run, serve, serve_report_json};

fn main() -> ExitCode {
    // `args_os` keeps non-UTF-8 entry paths intact instead of panicking in
    // `std::env::args`.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    match parse_args_os(args) {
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
        Ok(Invocation::Serve(serve_args)) => match serve(&serve_args) {
            Ok(report) => {
                if serve_args.metrics {
                    println!("{}", serve_report_json(&report));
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
