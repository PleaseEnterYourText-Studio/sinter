//! Command-line argument parsing for the `sinter` binary.
//!
//! Hand-written over [`std::env::args`] on purpose: the CLI surface is one
//! subcommand with a handful of flags, and the workspace keeps its dependency
//! set pinned to crates already verified in the offline cache (no `clap`).

use std::path::PathBuf;

use sinter_core::JitMode;

/// Usage text printed for `--help` and on argument errors.
pub const USAGE: &str = "\
usage: sinter run [options] <entry.ts>

Run a TypeScript/ESM entry module in per-core worker runtimes.

options:
  --workers <n>       number of worker runtimes (default: available parallelism)
  --cache-dir <dir>   enable the on-disk compile cache in <dir>
  --jit <on|off>      process-wide JIT mode (default: LIBJS_JIT or on)
  --metrics           print a JSON run report to stdout
  -h, --help          print this help";

/// Result of parsing the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// `sinter run ...`
    Run(RunArgs),
    /// `sinter --help`
    Help,
}

/// Parsed arguments of `sinter run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// Entry module path (resolved by `sinter-ts` relative to the current
    /// working directory).
    pub entry: PathBuf,
    /// Number of per-core worker runtimes to spawn (defaults to the machine's
    /// available parallelism, at least 1).
    pub workers: usize,
    /// Print a JSON run report to stdout when the run succeeds.
    pub metrics: bool,
    /// Optional on-disk compile cache directory.
    pub cache_dir: Option<PathBuf>,
    /// Explicit process-wide JIT mode; `None` keeps `LIBJS_JIT` / the engine
    /// default.
    pub jit: Option<JitMode>,
}

impl RunArgs {
    /// Default worker count: available parallelism, never zero.
    #[must_use]
    pub fn default_workers() -> usize {
        std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
    }
}

/// Command-line error (bad usage, not a runtime failure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgsError {
    message: String,
}

impl ArgsError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ArgsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ArgsError {}

/// Parses raw process arguments (including `argv[0]`).
///
/// # Errors
///
/// Returns [`ArgsError`] for an unknown command/option, a missing entry
/// module, a non-positive `--workers` value or an unrecognised `--jit` value.
pub fn parse_args<I>(args: I) -> Result<Invocation, ArgsError>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let _program = iter.next();
    let command = iter
        .next()
        .ok_or_else(|| ArgsError::new("missing command (expected `run`)"))?;
    if is_help(&command) {
        return Ok(Invocation::Help);
    }
    if command != "run" {
        return Err(ArgsError::new(format!(
            "unknown command `{command}` (expected `run`)"
        )));
    }
    parse_run_args(iter)
}

fn is_help(argument: &str) -> bool {
    argument == "-h" || argument == "--help"
}

fn parse_run_args<I>(args: I) -> Result<Invocation, ArgsError>
where
    I: IntoIterator<Item = String>,
{
    let mut entry: Option<PathBuf> = None;
    let mut workers = RunArgs::default_workers();
    let mut metrics = false;
    let mut cache_dir: Option<PathBuf> = None;
    let mut jit: Option<JitMode> = None;

    let mut args = args.into_iter();
    let mut positional_only = false;
    while let Some(argument) = args.next() {
        if positional_only {
            set_entry(&mut entry, &argument)?;
            continue;
        }
        if argument == "--" {
            positional_only = true;
            continue;
        }
        if is_help(&argument) {
            return Ok(Invocation::Help);
        }
        if !argument.starts_with('-') || argument == "-" {
            set_entry(&mut entry, &argument)?;
            continue;
        }

        let (flag, inline_value) = split_option(&argument);
        match flag.as_str() {
            "--workers" => {
                let value = option_value(&flag, inline_value, &mut args)?;
                workers = parse_workers(&value)?;
            }
            "--cache-dir" => {
                let value = option_value(&flag, inline_value, &mut args)?;
                if value.is_empty() {
                    return Err(ArgsError::new("--cache-dir requires a non-empty path"));
                }
                cache_dir = Some(PathBuf::from(value));
            }
            "--jit" => {
                let value = option_value(&flag, inline_value, &mut args)?;
                jit = Some(parse_jit(&value)?);
            }
            "--metrics" => {
                if inline_value.is_some() {
                    return Err(ArgsError::new("--metrics does not take a value"));
                }
                metrics = true;
            }
            _ => {
                return Err(ArgsError::new(format!("unknown option `{flag}`")));
            }
        }
    }

    let entry = entry.ok_or_else(|| ArgsError::new("missing entry module"))?;
    Ok(Invocation::Run(RunArgs {
        entry,
        workers,
        metrics,
        cache_dir,
        jit,
    }))
}

/// Splits `--flag=value` into `("--flag", Some("value"))`.
fn split_option(argument: &str) -> (String, Option<String>) {
    match argument.split_once('=') {
        Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
        None => (argument.to_owned(), None),
    }
}

fn option_value<I>(flag: &str, inline: Option<String>, args: &mut I) -> Result<String, ArgsError>
where
    I: Iterator<Item = String>,
{
    match inline {
        Some(value) => Ok(value),
        None => args
            .next()
            .ok_or_else(|| ArgsError::new(format!("{flag} requires a value"))),
    }
}

fn set_entry(entry: &mut Option<PathBuf>, argument: &str) -> Result<(), ArgsError> {
    if entry.is_some() {
        return Err(ArgsError::new(format!(
            "unexpected extra argument `{argument}`"
        )));
    }
    if argument.is_empty() {
        return Err(ArgsError::new("entry module path must not be empty"));
    }
    *entry = Some(PathBuf::from(argument));
    Ok(())
}

fn parse_workers(value: &str) -> Result<usize, ArgsError> {
    let workers = value
        .parse::<usize>()
        .map_err(|_| ArgsError::new(format!("invalid value `{value}` for --workers")))?;
    if workers == 0 {
        return Err(ArgsError::new("--workers must be at least 1"));
    }
    Ok(workers)
}

fn parse_jit(value: &str) -> Result<JitMode, ArgsError> {
    if value.eq_ignore_ascii_case("on") || value.eq_ignore_ascii_case("enabled") {
        Ok(JitMode::Enabled)
    } else if value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("disabled") {
        Ok(JitMode::Disabled)
    } else {
        Err(ArgsError::new(format!(
            "invalid value `{value}` for --jit (expected `on` or `off`)"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Invocation, ArgsError> {
        parse_args(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn run_with_defaults_uses_available_parallelism() {
        let invocation = parse(&["sinter", "run", "main.ts"]).expect("parse");
        let Invocation::Run(run) = invocation else {
            panic!("expected run");
        };
        assert_eq!(run.entry, PathBuf::from("main.ts"));
        assert_eq!(run.workers, RunArgs::default_workers());
        assert!(run.workers >= 1);
        assert!(!run.metrics);
        assert_eq!(run.cache_dir, None);
        assert_eq!(run.jit, None);
    }

    #[test]
    fn run_parses_all_options_in_both_value_forms() {
        let invocation = parse(&[
            "sinter",
            "run",
            "--workers=3",
            "--cache-dir",
            "/tmp/cache",
            "--jit=off",
            "--metrics",
            "src/entry.tsx",
        ])
        .expect("parse");
        let Invocation::Run(run) = invocation else {
            panic!("expected run");
        };
        assert_eq!(run.entry, PathBuf::from("src/entry.tsx"));
        assert_eq!(run.workers, 3);
        assert_eq!(run.cache_dir, Some(PathBuf::from("/tmp/cache")));
        assert_eq!(run.jit, Some(JitMode::Disabled));
        assert!(run.metrics);

        let invocation = parse(&[
            "sinter",
            "run",
            "main.ts",
            "--workers",
            "2",
            "--jit",
            "on",
            "--cache-dir=/tmp/c",
        ])
        .expect("parse");
        let Invocation::Run(run) = invocation else {
            panic!("expected run");
        };
        assert_eq!(run.workers, 2);
        assert_eq!(run.jit, Some(JitMode::Enabled));
        assert_eq!(run.cache_dir, Some(PathBuf::from("/tmp/c")));
    }

    #[test]
    fn help_is_recognised_as_command_and_option() {
        assert_eq!(parse(&["sinter", "--help"]), Ok(Invocation::Help));
        assert_eq!(parse(&["sinter", "-h"]), Ok(Invocation::Help));
        assert_eq!(parse(&["sinter", "run", "--help"]), Ok(Invocation::Help));
    }

    #[test]
    fn rejects_bad_usage() {
        for (args, needle) in [
            (&["sinter"][..], "missing command"),
            (&["sinter", "build", "x"][..], "unknown command"),
            (&["sinter", "run"][..], "missing entry"),
            (
                &["sinter", "run", "a.ts", "b.ts"][..],
                "unexpected extra argument",
            ),
            (
                &["sinter", "run", "--workers", "0", "a.ts"][..],
                "at least 1",
            ),
            (
                &["sinter", "run", "--workers", "x", "a.ts"][..],
                "invalid value",
            ),
            (
                &["sinter", "run", "--jit", "maybe", "a.ts"][..],
                "expected `on` or `off`",
            ),
            (
                &["sinter", "run", "--metrics=1", "a.ts"][..],
                "does not take a value",
            ),
            (&["sinter", "run", "--bogus", "a.ts"][..], "unknown option"),
            (&["sinter", "run", "--workers"][..], "requires a value"),
            (
                &["sinter", "run", "--cache-dir", "", "a.ts"][..],
                "non-empty path",
            ),
        ] {
            let error = parse(args).expect_err(&format!("{args:?} should fail"));
            assert!(
                error.to_string().contains(needle),
                "{args:?}: expected `{needle}` in `{error}`"
            );
        }
    }
}
