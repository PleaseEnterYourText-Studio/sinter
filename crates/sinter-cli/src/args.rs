//! Command-line argument parsing for the `sinter` binary.
//!
//! Hand-written over [`std::env::args_os`] on purpose: the CLI surface is one
//! subcommand with a handful of flags, and the workspace keeps its dependency
//! set pinned to crates already verified in the offline cache (no `clap`).
//! Positional entry paths are kept as `OsString`/`PathBuf` so non-UTF-8 file
//! names reach the loader instead of panicking in the argument parser.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use sinter_core::{JitMode, NetPermissions, NetRuleSet, Permissions};

/// Hard upper bound on `--workers`.
///
/// Each worker owns a full `RuntimeCore` (VM, realm, extensions), so an
/// unbounded value turns a single flag into thread/memory exhaustion. 64 is
/// far above any practical core count while still bounded.
pub const MAX_WORKERS: usize = 64;

/// Default `--listen` address of `sinter serve`: loopback only, port 8080.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8080";

/// Usage text printed for `--help` and on argument errors.
pub const USAGE: &str = "\
usage: sinter run [options] <entry.ts>
       sinter serve [options] <entry.ts>

Run a TypeScript/ESM entry module, or serve HTTP/1.1 requests with it.

commands:
  run                 evaluate the entry module in per-core worker runtimes
  serve               serve HTTP/1.1 with the entry module's default-exported
                      `(request: Request) => Response | Promise<Response>` handler

common options:
  --workers <n>       worker runtimes, 1..=64 (run default: available parallelism; serve default: 1)
  --cache-dir <dir>   enable the on-disk compile cache in <dir> (private directory)
  --jit <on|off>      process-wide JIT mode (default: LIBJS_JIT or on)
  --timeout-ms <ms>   fail when module execution (run) or a serve request exceeds <ms>
  --metrics           print a JSON run report to stdout (serve: after shutdown)
  --allow-net[=<list>] allow outbound network access (all, or comma-separated host[:port] rules)
  --deny-net[=<list>]  deny outbound network access (all, or comma-separated host[:port] rules)
  -A, --allow-all     allow all permissions (currently network)
  -h, --help          print this help

serve options:
  --listen <ip:port>  bind address (default: 127.0.0.1:8080; port 0 picks a free port)
                      Workers share the port with SO_REUSEPORT; each worker owns
                      its own runtime and evaluates its own entry module.
                      --allow-net/--deny-net/-A govern outbound fetch() only,
                      not the --listen address.";

/// Result of parsing the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// `sinter run ...`
    Run(RunArgs),
    /// `sinter serve ...`
    Serve(ServeArgs),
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

/// Parsed arguments of the opt-in `sinter serve` HTTP ingress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeArgs {
    /// Entry module path. It must default-export a request handler function.
    pub entry: PathBuf,
    /// Address every worker binds with `SO_REUSEPORT` (port 0 picks a free
    /// port once on the main thread and shares it across workers).
    pub listen: SocketAddr,
    /// Number of per-core worker runtimes (default: 1). Each worker evaluates
    /// its own copy of the module graph and owns one listening socket.
    pub workers: usize,
    /// Print a JSON lifecycle report to stdout after graceful shutdown.
    pub metrics: bool,
    /// Optional on-disk compile cache directory.
    pub cache_dir: Option<PathBuf>,
    /// Explicit process-wide JIT mode.
    pub jit: Option<JitMode>,
    /// Optional wall-clock budget for startup module evaluation and for each
    /// request handler to settle (synchronous JS loops are not preempted).
    pub timeout: Option<Duration>,
    /// Outbound permission snapshot handed to every worker runtime; the
    /// `--listen` address itself is operator-controlled and not gated by it.
    pub permissions: Permissions,
}

impl ServeArgs {
    /// Default worker count for `sinter serve`: a single runtime, so module
    /// state is not silently duplicated across workers unless requested.
    #[must_use]
    pub const fn default_workers() -> usize {
        1
    }

    /// Default listen address (`127.0.0.1:8080`).
    #[must_use]
    pub fn default_listen() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 8080))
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
        .ok_or_else(|| ArgsError::new("missing command (expected `run` or `serve`)"))?;
    let Some(command) = command.to_str() else {
        return Err(ArgsError::new("command is not valid UTF-8"));
    };
    if is_help(command) {
        return Ok(Invocation::Help);
    }
    let command = match command {
        "run" => Command::Run,
        "serve" => Command::Serve,
        other => {
            return Err(ArgsError::new(format!(
                "unknown command `{other}` (expected `run` or `serve`)"
            )));
        }
    };
    parse_command_args(command, iter)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Run,
    Serve,
}

fn is_help(argument: &str) -> bool {
    argument == "-h" || argument == "--help"
}

/// Options shared by `run` and `serve`, before command-specific defaults and
/// validation are applied.
struct ParsedOptions {
    entry: Option<PathBuf>,
    workers: usize,
    metrics: bool,
    cache_dir: Option<PathBuf>,
    jit: Option<JitMode>,
    timeout: Option<Duration>,
    allow_all: bool,
    net_allow: NetRuleSet,
    net_deny: NetRuleSet,
    listen: Option<SocketAddr>,
}

fn parse_command_args<I>(command: Command, args: I) -> Result<Invocation, ArgsError>
where
    I: IntoIterator<Item = OsString>,
{
    let default_workers = match command {
        Command::Run => RunArgs::default_workers(),
        Command::Serve => ServeArgs::default_workers(),
    };
    let mut options = ParsedOptions {
        entry: None,
        workers: default_workers,
        metrics: false,
        cache_dir: None,
        jit: None,
        timeout: None,
        allow_all: false,
        net_allow: NetRuleSet::empty(),
        net_deny: NetRuleSet::empty(),
        listen: None,
    };

    let mut args = args.into_iter();
    let mut positional_only = false;
    while let Some(argument) = args.next() {
        if positional_only {
            set_entry(&mut options.entry, argument)?;
            continue;
        }
        let Some(text) = argument.to_str() else {
            // A non-UTF-8 argument cannot name a known ASCII flag, so it is
            // only valid as a positional entry path.
            if argument.to_string_lossy().starts_with('-') {
                return Err(ArgsError::new("option is not valid UTF-8"));
            }
            set_entry(&mut options.entry, argument)?;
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
            set_entry(&mut options.entry, argument)?;
            continue;
        }

        let (flag, inline_value) = split_option(text);
        match flag {
            "--workers" => {
                let value = option_value(flag, inline_value, &mut args)?;
                options.workers = parse_workers(&value)?;
            }
            "--cache-dir" => {
                let value = option_value_os(flag, inline_value, &mut args)?;
                if value.is_empty() {
                    return Err(ArgsError::new("--cache-dir requires a non-empty path"));
                }
                options.cache_dir = Some(PathBuf::from(value));
            }
            "--jit" => {
                let value = option_value(flag, inline_value, &mut args)?;
                options.jit = Some(parse_jit(&value)?);
            }
            "--timeout-ms" => {
                let value = option_value(flag, inline_value, &mut args)?;
                options.timeout = Some(parse_timeout_ms(&value)?);
            }
            "--metrics" => {
                if inline_value.is_some() {
                    return Err(ArgsError::new("--metrics does not take a value"));
                }
                options.metrics = true;
            }
            "--allow-all" | "-A" => {
                if inline_value.is_some() {
                    return Err(ArgsError::new(format!("{flag} does not take a value")));
                }
                options.allow_all = true;
            }
            "--allow-net" => match inline_value {
                None => options.net_allow.extend(NetRuleSet::any()),
                Some(value) => {
                    options.net_allow.extend(parse_net_rules(flag, value)?);
                }
            },
            "--deny-net" => match inline_value {
                None => options.net_deny.extend(NetRuleSet::any()),
                Some(value) => {
                    options.net_deny.extend(parse_net_rules(flag, value)?);
                }
            },
            "--listen" if command == Command::Serve => {
                let value = option_value(flag, inline_value, &mut args)?;
                options.listen = Some(parse_listen(&value)?);
            }
            _ => {
                return Err(ArgsError::new(format!("unknown option `{flag}`")));
            }
        }
    }

    let entry = options
        .entry
        .ok_or_else(|| ArgsError::new("missing entry module"))?;
    let permissions = finish_permissions(options.allow_all, options.net_allow, options.net_deny);
    match command {
        Command::Run => Ok(Invocation::Run(RunArgs {
            entry,
            workers: options.workers,
            metrics: options.metrics,
            cache_dir: options.cache_dir,
            jit: options.jit,
            timeout: options.timeout,
            permissions,
        })),
        Command::Serve => Ok(Invocation::Serve(ServeArgs {
            entry,
            listen: options.listen.unwrap_or_else(ServeArgs::default_listen),
            workers: options.workers,
            metrics: options.metrics,
            cache_dir: options.cache_dir,
            jit: options.jit,
            timeout: options.timeout,
            permissions,
        })),
    }
}

fn finish_permissions(allow_all: bool, net_allow: NetRuleSet, net_deny: NetRuleSet) -> Permissions {
    let net = if allow_all {
        NetPermissions::new(NetRuleSet::any(), net_deny)
    } else {
        NetPermissions::new(net_allow, net_deny)
    };
    if allow_all {
        Permissions::allow_all().with_net(net)
    } else {
        Permissions::deny_all().with_net(net)
    }
}

fn parse_listen(value: &str) -> Result<SocketAddr, ArgsError> {
    SocketAddr::from_str(value).map_err(|error| {
        ArgsError::new(format!(
            "invalid value `{value}` for --listen (expected <ip>:<port>): {error}"
        ))
    })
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

    #[test]
    fn serve_uses_loopback_defaults_and_accepts_all_common_options() {
        let Invocation::Serve(serve) = parse(&["sinter", "serve", "entry.ts"]).expect("parse")
        else {
            panic!("expected serve");
        };
        assert_eq!(serve.entry, PathBuf::from("entry.ts"));
        assert_eq!(serve.listen, SocketAddr::from(([127, 0, 0, 1], 8080)));
        assert_eq!(serve.workers, 1);
        assert!(!serve.metrics);
        assert_eq!(serve.cache_dir, None);
        assert_eq!(serve.jit, None);
        assert_eq!(serve.timeout, None);
        assert_eq!(serve.permissions, Permissions::deny_all());

        let Invocation::Serve(serve) = parse(&[
            "sinter",
            "serve",
            "--listen=[::1]:9000",
            "--workers=3",
            "--cache-dir",
            "/tmp/cache",
            "--jit=on",
            "--timeout-ms",
            "750",
            "--metrics",
            "--allow-net=example.com:443",
            "--deny-net=127.0.0.1",
            "server.ts",
        ])
        .expect("parse serve") else {
            panic!("expected serve");
        };
        assert_eq!(serve.entry, PathBuf::from("server.ts"));
        assert_eq!(
            serve.listen,
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 9000))
        );
        assert_eq!(serve.workers, 3);
        assert!(serve.metrics);
        assert_eq!(serve.cache_dir, Some(PathBuf::from("/tmp/cache")));
        assert_eq!(serve.jit, Some(JitMode::Enabled));
        assert_eq!(serve.timeout, Some(Duration::from_millis(750)));
        let allowed = NetTarget::new("example.com", 443).expect("target");
        let denied = NetTarget::new("127.0.0.1", 80).expect("target");
        assert!(serve.permissions.check_net(&allowed).is_ok());
        assert_eq!(
            serve.permissions.check_net(&denied).unwrap_err().reason(),
            DenyReason::ExplicitDeny
        );
    }

    #[test]
    fn serve_flag_is_only_valid_for_the_serve_command() {
        for (args, needle) in [
            (&["sinter", "serve"][..], "missing entry"),
            (&["sinter", "serve", "--listen"][..], "requires a value"),
            (
                &["sinter", "serve", "--listen", "not-an-address", "a.ts"][..],
                "--listen",
            ),
            (
                &["sinter", "serve", "--listen=localhost:8080", "a.ts"][..],
                "--listen",
            ),
            (
                &["sinter", "serve", "--listen=127.0.0.1", "a.ts"][..],
                "--listen",
            ),
            (&["sinter", "serve", "--listen=", "a.ts"][..], "--listen"),
            (
                &["sinter", "run", "--listen=127.0.0.1:8080", "a.ts"][..],
                "unknown option",
            ),
        ] {
            let error = parse(args).expect_err(&format!("{args:?} should fail"));
            assert!(
                error.to_string().contains(needle),
                "{args:?}: expected `{needle}` in `{error}`"
            );
        }

        // `--listen` is not consumed by a following bare `--allow-net`, and
        // workers/timeout validation is shared with `run`.
        let Invocation::Serve(serve) = parse(&[
            "sinter",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--workers",
            "2",
            "entry.ts",
        ])
        .expect("parse serve") else {
            panic!("expected serve");
        };
        assert_eq!(serve.listen, SocketAddr::from(([127, 0, 0, 1], 0)));
        assert_eq!(serve.workers, 2);
        assert_eq!(serve.permissions, Permissions::deny_all());

        let error = parse(&["sinter", "serve", "--workers", "0", "a.ts"]).expect_err("zero");
        assert!(error.to_string().contains("at least 1"), "{error}");
        let error = parse(&["sinter", "serve", "--workers", "65", "a.ts"]).expect_err("too many");
        assert!(error.to_string().contains("at most"), "{error}");
    }

    #[test]
    fn serve_accepts_ephemeral_ipv4_and_help() {
        let Invocation::Serve(serve) =
            parse(&["sinter", "serve", "--listen", "127.0.0.1:0", "a.ts"]).expect("parse serve")
        else {
            panic!("expected serve");
        };
        assert_eq!(serve.listen, SocketAddr::from(([127, 0, 0, 1], 0)));
        assert_eq!(parse(&["sinter", "serve", "--help"]), Ok(Invocation::Help));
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
