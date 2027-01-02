//! Command-line argument parsing for the `sinter` binary.
//!
//! Hand-written over [`std::env::args_os`] on purpose: the CLI surface is one
//! subcommand with a handful of flags, and the workspace keeps its dependency
//! set pinned to crates already verified in the offline cache (no `clap`).
//! Positional entry paths are kept as `OsString`/`PathBuf` so non-UTF-8 file
//! names reach the loader instead of panicking in the argument parser.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use sinter_core::{JitMode, NetPermissions, NetRuleSet, Permissions};

/// Hard upper bound on `--workers`.
///
/// Each worker owns a full `RuntimeCore` (VM, realm, extensions), so an
/// unbounded value turns a single flag into thread/memory exhaustion. 64 is
/// far above any practical core count while still bounded.
pub const MAX_WORKERS: usize = 64;

/// Usage text printed for `--help` and on argument errors.
pub const USAGE: &str = "\
usage: sinter run [options] <entry.ts>

Run a TypeScript/ESM entry module in per-core worker runtimes.

options:
  --workers <n>       worker runtimes, 1..=64 (default: available parallelism)
  --cache-dir <dir>   enable the on-disk compile cache in <dir> (private directory)
  --jit <on|off>      process-wide JIT mode (default: LIBJS_JIT or on)
  --timeout-ms <ms>   fail when module execution does not settle within <ms>
  --metrics           print a JSON run report to stdout
  --allow-net[=<list>] allow network access (all, or comma-separated host[:port] rules)
  --deny-net[=<list>]  deny network access (all, or comma-separated host[:port] rules)
  -A, --allow-all     allow all permissions (currently network)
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
    /// available parallelism, capped at [`MAX_WORKERS`]).
    pub workers: usize,
    /// Print a JSON run report to stdout when the run succeeds.
    pub metrics: bool,
    /// Optional on-disk compile cache directory.
    pub cache_dir: Option<PathBuf>,
    /// Explicit process-wide JIT mode; `None` keeps `LIBJS_JIT` / the engine
    /// default.
    pub jit: Option<JitMode>,
    /// Optional wall-clock budget for evaluating the module graph and draining
    /// pending async work.
    pub timeout: Option<Duration>,
    /// Permission snapshot handed to every worker runtime. Defaults to
    /// fail-closed (`Permissions::deny_all()`).
    pub permissions: Permissions,
}

impl RunArgs {
    /// Default worker count: available parallelism capped at [`MAX_WORKERS`],
    /// never zero.
    #[must_use]
    pub fn default_workers() -> usize {
        std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .min(MAX_WORKERS)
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

/// Parses raw UTF-8 process arguments (including `argv[0]`).
///
/// Convenience wrapper over [`parse_args_os`] for tests and callers holding
/// `String`s.
///
/// # Errors
///
/// Returns [`ArgsError`] for an unknown command/option, a missing entry
/// module, an out-of-range `--workers` value, an invalid `--timeout-ms` value
/// or an unrecognised `--jit` value.
pub fn parse_args<I>(args: I) -> Result<Invocation, ArgsError>
where
    I: IntoIterator<Item = String>,
{
    parse_args_os(args.into_iter().map(OsString::from))
}

/// Parses raw process arguments (including `argv[0]`) without requiring
/// UTF-8 for the entry path or the program name.
///
/// # Errors
///
/// Returns [`ArgsError`] for an unknown command/option, a missing entry
/// module, a non-UTF-8 option, an out-of-range `--workers` value, an invalid
/// `--timeout-ms` value or an unrecognised `--jit` value.
pub fn parse_args_os<I>(args: I) -> Result<Invocation, ArgsError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut iter = args.into_iter();
    let _program = iter.next();
    let command = iter
        .next()
        .ok_or_else(|| ArgsError::new("missing command (expected `run`)"))?;
    let Some(command) = command.to_str() else {
        return Err(ArgsError::new("command is not valid UTF-8"));
    };
    if is_help(command) {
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
    I: IntoIterator<Item = OsString>,
{
    let mut entry: Option<PathBuf> = None;
    let mut workers = RunArgs::default_workers();
    let mut metrics = false;
    let mut cache_dir: Option<PathBuf> = None;
    let mut jit: Option<JitMode> = None;
    let mut timeout: Option<Duration> = None;
    let mut allow_all = false;
    let mut net_allow = NetRuleSet::empty();
    let mut net_deny = NetRuleSet::empty();

    let mut args = args.into_iter();
    let mut positional_only = false;
    while let Some(argument) = args.next() {
        if positional_only {
            set_entry(&mut entry, argument)?;
            continue;
        }
        let Some(text) = argument.to_str() else {
            // A non-UTF-8 argument cannot name a known ASCII flag, so it is
            // only valid as a positional entry path.
            if argument.to_string_lossy().starts_with('-') {
                return Err(ArgsError::new("option is not valid UTF-8"));
            }
            set_entry(&mut entry, argument)?;
            continue;
        };
        if text == "--" {
            positional_only = true;
            continue;
        }
        if is_help(text) {
            return Ok(Invocation::Help);
        }
        if !text.starts_with('-') || text == "-" {
            set_entry(&mut entry, argument)?;
            continue;
        }

        let (flag, inline_value) = split_option(text);
        match flag {
            "--workers" => {
                let value = option_value(flag, inline_value, &mut args)?;
                workers = parse_workers(&value)?;
            }
            "--cache-dir" => {
                let value = option_value_os(flag, inline_value, &mut args)?;
                if value.is_empty() {
                    return Err(ArgsError::new("--cache-dir requires a non-empty path"));
                }
                cache_dir = Some(PathBuf::from(value));
            }
            "--jit" => {
                let value = option_value(flag, inline_value, &mut args)?;
                jit = Some(parse_jit(&value)?);
            }
            "--timeout-ms" => {
                let value = option_value(flag, inline_value, &mut args)?;
                timeout = Some(parse_timeout_ms(&value)?);
            }
            "--metrics" => {
                if inline_value.is_some() {
                    return Err(ArgsError::new("--metrics does not take a value"));
                }
                metrics = true;
            }
            "--allow-all" | "-A" => {
                if inline_value.is_some() {
                    return Err(ArgsError::new(format!("{flag} does not take a value")));
                }
                allow_all = true;
            }
            "--allow-net" => match inline_value {
                None => net_allow.extend(NetRuleSet::any()),
                Some(value) => net_allow.extend(parse_net_rules(flag, value)?),
            },
            "--deny-net" => match inline_value {
                None => net_deny.extend(NetRuleSet::any()),
                Some(value) => net_deny.extend(parse_net_rules(flag, value)?),
            },
            _ => {
                return Err(ArgsError::new(format!("unknown option `{flag}`")));
            }
        }
    }

    let entry = entry.ok_or_else(|| ArgsError::new("missing entry module"))?;
    let net = if allow_all {
        NetPermissions::new(NetRuleSet::any(), net_deny)
    } else {
        NetPermissions::new(net_allow, net_deny)
    };
    let permissions = if allow_all {
        Permissions::allow_all().with_net(net)
    } else {
        Permissions::deny_all().with_net(net)
    };
    Ok(Invocation::Run(RunArgs {
        entry,
        workers,
        metrics,
        cache_dir,
        jit,
        timeout,
        permissions,
    }))
}

/// Parses the comma-separated rule list of `--allow-net` / `--deny-net`.
fn parse_net_rules(flag: &str, value: &str) -> Result<NetRuleSet, ArgsError> {
    if value.is_empty() {
        return Err(ArgsError::new(format!(
            "{flag} requires a non-empty rule list (omit `=` to allow/deny all)"
        )));
    }
    NetRuleSet::parse_list(value)
        .map_err(|error| ArgsError::new(format!("invalid value for {flag}: {error}")))
}

/// Splits `--flag=value` into `("--flag", Some("value"))`.
fn split_option(argument: &str) -> (&str, Option<&str>) {
    match argument.split_once('=') {
        Some((flag, value)) => (flag, Some(value)),
        None => (argument, None),
    }
}

fn option_value_os<I>(flag: &str, inline: Option<&str>, args: &mut I) -> Result<OsString, ArgsError>
where
    I: Iterator<Item = OsString>,
{
    match inline {
        Some(value) => Ok(OsString::from(value)),
        None => args
            .next()
            .ok_or_else(|| ArgsError::new(format!("{flag} requires a value"))),
    }
}

fn option_value<I>(flag: &str, inline: Option<&str>, args: &mut I) -> Result<String, ArgsError>
where
    I: Iterator<Item = OsString>,
{
    let value = option_value_os(flag, inline, args)?;
    value
        .into_string()
        .map_err(|_| ArgsError::new(format!("{flag} requires a valid UTF-8 value")))
}

fn set_entry(entry: &mut Option<PathBuf>, argument: OsString) -> Result<(), ArgsError> {
    if entry.is_some() {
        return Err(ArgsError::new(format!(
            "unexpected extra argument `{}`",
            argument.to_string_lossy()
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
    if workers > MAX_WORKERS {
        return Err(ArgsError::new(format!(
            "--workers must be at most {MAX_WORKERS}"
        )));
    }
    Ok(workers)
}

fn parse_timeout_ms(value: &str) -> Result<Duration, ArgsError> {
    let millis = value
        .parse::<u64>()
        .map_err(|_| ArgsError::new(format!("invalid value `{value}` for --timeout-ms")))?;
    if millis == 0 {
        return Err(ArgsError::new("--timeout-ms must be at least 1"));
    }
    Ok(Duration::from_millis(millis))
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
    use sinter_core::{DenyReason, NetTarget};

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
        assert!(run.workers <= MAX_WORKERS);
        assert!(!run.metrics);
        assert_eq!(run.cache_dir, None);
        assert_eq!(run.jit, None);
        assert_eq!(run.timeout, None);
        assert_eq!(run.permissions, Permissions::deny_all());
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
            "--timeout-ms",
            "2500",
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
        assert_eq!(run.timeout, Some(Duration::from_millis(2500)));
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
        assert_eq!(run.timeout, None);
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
                &["sinter", "run", "--workers", "100000", "a.ts"][..],
                "at most",
            ),
            (
                &["sinter", "run", "--jit", "maybe", "a.ts"][..],
                "expected `on` or `off`",
            ),
            (
                &["sinter", "run", "--timeout-ms", "0", "a.ts"][..],
                "at least 1",
            ),
            (
                &["sinter", "run", "--timeout-ms", "soon", "a.ts"][..],
                "invalid value",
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
            (
                &["sinter", "run", "--allow-net=", "a.ts"][..],
                "non-empty rule list",
            ),
            (
                &["sinter", "run", "--allow-net=http://example.com", "a.ts"][..],
                "not a URL",
            ),
            (
                &["sinter", "run", "--allow-net=::1", "a.ts"][..],
                "enclosed in brackets",
            ),
            (
                &["sinter", "run", "--allow-net=::1:443", "a.ts"][..],
                "enclosed in brackets",
            ),
            (
                &["sinter", "run", "--deny-net=::ffff:127.0.0.1", "a.ts"][..],
                "enclosed in brackets",
            ),
            (
                &["sinter", "run", "--allow-net=example.com:bad", "a.ts"][..],
                "port must be a number",
            ),
            (
                &["sinter", "run", "--deny-net=", "a.ts"][..],
                "non-empty rule list",
            ),
            (
                &["sinter", "run", "-A=1", "a.ts"][..],
                "does not take a value",
            ),
            (
                &["sinter", "run", "--allow-all=1", "a.ts"][..],
                "does not take a value",
            ),
        ] {
            let error = parse(args).expect_err(&format!("{args:?} should fail"));
            assert!(
                error.to_string().contains(needle),
                "{args:?}: expected `{needle}` in `{error}`"
            );
        }
    }

    #[test]
    fn parses_network_permission_flags() {
        fn permissions(args: &[&str]) -> Permissions {
            let Invocation::Run(run) = parse(args).expect("parse") else {
                panic!("expected run");
            };
            run.permissions
        }

        let loopback = NetTarget::new("127.0.0.1", 8080).expect("target");
        let other = NetTarget::new("example.com", 443).expect("target");

        // Default is fail-closed.
        let default = permissions(&["sinter", "run", "a.ts"]);
        assert_eq!(default, Permissions::deny_all());
        assert_eq!(
            default.check_net(&loopback).unwrap_err().reason(),
            DenyReason::DefaultDeny
        );

        // Bare --allow-net allows every network target.
        let all = permissions(&["sinter", "run", "--allow-net", "a.ts"]);
        assert_eq!(all, Permissions::allow_all());
        assert!(all.check_net(&loopback).is_ok());

        // --allow-net=<list> allows only listed targets/ports.
        let listed = permissions(&[
            "sinter",
            "run",
            "--allow-net=127.0.0.1:8080,example.com",
            "a.ts",
        ]);
        assert!(listed.check_net(&loopback).is_ok());
        assert!(
            listed
                .check_net(&NetTarget::new("127.0.0.1", 8081).unwrap())
                .is_err()
        );
        assert!(listed.check_net(&other).is_ok());
        assert!(
            listed
                .check_net(&NetTarget::new("other.test", 443).unwrap())
                .is_err()
        );

        // Repeated flags accumulate.
        let repeated = permissions(&[
            "sinter",
            "run",
            "--allow-net=127.0.0.1:8080",
            "--allow-net=example.com:443",
            "a.ts",
        ]);
        assert!(repeated.check_net(&loopback).is_ok());
        assert!(repeated.check_net(&other).is_ok());

        // Deny wins over allow, including allow-all.
        let denied = permissions(&[
            "sinter",
            "run",
            "--allow-net",
            "--deny-net=127.0.0.1",
            "a.ts",
        ]);
        let error = denied.check_net(&loopback).expect_err("deny wins");
        assert_eq!(error.reason(), DenyReason::ExplicitDeny);
        assert!(denied.check_net(&other).is_ok());

        let deny_all_net = permissions(&["sinter", "run", "--deny-net", "a.ts"]);
        assert_eq!(
            deny_all_net.check_net(&other).unwrap_err().reason(),
            DenyReason::ExplicitDeny
        );

        // -A and --allow-all allow all permissions.
        assert_eq!(
            permissions(&["sinter", "run", "-A", "a.ts"]),
            Permissions::allow_all()
        );
        assert_eq!(
            permissions(&["sinter", "run", "--allow-all", "a.ts"]),
            Permissions::allow_all()
        );
        let allow_all_with_deny =
            permissions(&["sinter", "run", "-A", "--deny-net=127.0.0.1:8080", "a.ts"]);
        assert!(allow_all_with_deny.check_net(&loopback).is_err());
        assert!(allow_all_with_deny.check_net(&other).is_ok());

        // IPv6 rules require brackets; equivalent spellings canonicalize.
        let ipv6 = permissions(&[
            "sinter",
            "run",
            "--allow-net=[::ffff:127.0.0.1]:8080,[::1]:443",
            "a.ts",
        ]);
        assert!(ipv6.check_net(&loopback).is_ok());
        assert!(ipv6.check_net(&NetTarget::new("::1", 443).unwrap()).is_ok());
        let underscore = permissions(&["sinter", "run", "--allow-net=my_host:8080", "a.ts"]);
        assert!(
            underscore
                .check_net(&NetTarget::new("MY_HOST", 8080).unwrap())
                .is_ok()
        );
        let deny_mapped = permissions(&[
            "sinter",
            "run",
            "-A",
            "--deny-net=[::ffff:127.0.0.1]",
            "a.ts",
        ]);
        assert_eq!(
            deny_mapped.check_net(&loopback).unwrap_err().reason(),
            DenyReason::ExplicitDeny
        );
    }

    #[test]
    fn network_permission_flags_accumulate_in_any_order() {
        fn run(args: &[&str]) -> RunArgs {
            let Invocation::Run(run) = parse(args).expect("parse") else {
                panic!("expected run");
            };
            run
        }

        let loopback = NetTarget::new("127.0.0.1", 8080).expect("target");
        let loopback_other = NetTarget::new("127.0.0.1", 8081).expect("target");
        let example = NetTarget::new("example.com", 443).expect("target");

        // A bare `--allow-net` does not consume the next token as a rule list:
        // the next token stays the entry module.
        let bare_allow = run(&["sinter", "run", "--allow-net", "entry.ts"]);
        assert_eq!(bare_allow.entry, PathBuf::from("entry.ts"));
        assert!(bare_allow.permissions.check_net(&example).is_ok());
        let bare_deny = run(&["sinter", "run", "--deny-net", "entry.ts"]);
        assert_eq!(bare_deny.entry, PathBuf::from("entry.ts"));
        assert_eq!(
            bare_deny
                .permissions
                .check_net(&example)
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );

        // Deny listed before allow still wins.
        let deny_first = run(&[
            "sinter",
            "run",
            "--deny-net=127.0.0.1",
            "--allow-net=127.0.0.1:8080",
            "entry.ts",
        ]);
        assert_eq!(
            deny_first
                .permissions
                .check_net(&loopback)
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
        // A bare deny-all denies everything even if allow rules follow.
        let deny_all_then_allow = run(&[
            "sinter",
            "run",
            "--deny-net",
            "--allow-net=example.com:443",
            "entry.ts",
        ]);
        assert_eq!(
            deny_all_then_allow
                .permissions
                .check_net(&example)
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );

        // Interleaved repeated allow/deny flags accumulate independently, and
        // the order of -A relative to --deny-net does not matter.
        let interleaved = run(&[
            "sinter",
            "run",
            "--allow-net=127.0.0.1:8080",
            "--deny-net=127.0.0.1:8081",
            "--allow-net=example.com:443",
            "--deny-net=example.com:443",
            "entry.ts",
        ]);
        assert!(interleaved.permissions.check_net(&loopback).is_ok());
        assert_eq!(
            interleaved
                .permissions
                .check_net(&loopback_other)
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
        assert_eq!(
            interleaved
                .permissions
                .check_net(&example)
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );

        let allow_all_first = run(&[
            "sinter",
            "run",
            "-A",
            "--deny-net=127.0.0.1:8080",
            "entry.ts",
        ]);
        let deny_first_allow_all = run(&[
            "sinter",
            "run",
            "--deny-net=127.0.0.1:8080",
            "-A",
            "entry.ts",
        ]);
        assert_eq!(
            allow_all_first.permissions,
            deny_first_allow_all.permissions
        );
        assert_eq!(
            deny_first_allow_all
                .permissions
                .check_net(&loopback)
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
        assert!(deny_first_allow_all.permissions.check_net(&example).is_ok());

        // Even with explicit allow rules, a later bare --deny-net wins.
        let env_layout = run(&[
            "sinter",
            "run",
            "--allow-net=example.com",
            "--allow-net=127.0.0.1",
            "--deny-net=example.com",
            "entry.ts",
        ]);
        assert_eq!(
            env_layout
                .permissions
                .check_net(&example)
                .unwrap_err()
                .reason(),
            DenyReason::ExplicitDeny
        );
        assert!(env_layout.permissions.check_net(&loopback).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn parse_args_os_accepts_non_utf8_entry_paths() {
        use std::os::unix::ffi::OsStringExt;

        let entry = OsString::from_vec(vec![b'b', b'a', b'd', 0xff, b'.', b't', b's']);
        let invocation = parse_args_os([
            OsString::from("sinter"),
            OsString::from("run"),
            OsString::from("--workers"),
            OsString::from("1"),
            entry.clone(),
        ])
        .expect("non-UTF-8 entry path parses");
        let Invocation::Run(run) = invocation else {
            panic!("expected run");
        };
        assert_eq!(run.entry, PathBuf::from(entry));

        let bad_option = OsString::from_vec(vec![b'-', b'-', 0xff]);
        let error = parse_args_os([
            OsString::from("sinter"),
            OsString::from("run"),
            bad_option,
            OsString::from("a.ts"),
        ])
        .expect_err("non-UTF-8 option rejected");
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
    }
}
