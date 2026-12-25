//! `kd` — a small personal CLI toolbox for GitHub repo management,
//! Ubicloud worker VM management, and YouTube thumbnail operations.

mod cmd;

use clap::{ArgAction, Parser};
use tracing_subscriber::filter::LevelFilter;

#[derive(Parser)]
#[command(name = "kd")]
#[command(about = "Small personal toolbox")]
struct Cli {
    /// Increase verbosity (-v = DEBUG, -vv = TRACE)
    #[arg(short, long, action = ArgAction::Count, global = true)]
    verbose: u8,

    /// Decrease verbosity (-q = WARN, -qq = ERROR, -qqq = OFF)
    #[arg(short, long, action = ArgAction::Count, global = true)]
    quiet: u8,

    #[command(subcommand)]
    command: cmd::Commands,
}

/// Resolve log verbosity from the mutually-exclusive `-v/--verbose`
/// and `-q/--quiet` flags so `main` can stay focused on orchestration.
fn resolve_log_level(verbose: u8, quiet: u8) -> anyhow::Result<LevelFilter> {
    let level = match (verbose, quiet) {
        (0, 0) => LevelFilter::INFO,
        (1, 0) => LevelFilter::DEBUG,
        (_, 0) => LevelFilter::TRACE,
        (0, 1) => LevelFilter::WARN,
        (0, 2) => LevelFilter::ERROR,
        (0, _) => LevelFilter::OFF,
        _ => anyhow::bail!("Cannot use both --verbose and --quiet"),
    };

    Ok(level)
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let level = resolve_log_level(cli.verbose, cli.quiet)?;

    // Log to stderr so stdout remains clean for machine-readable output.
    // Color only on a terminal: under systemd (`monitor run`) stderr goes
    // to the journal, where escape codes show up as literal noise.
    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // Otherwise a log line that cannot be written (`kd ... 2>&1 | head`)
        // panics, wherever kd happens to be.
        .log_internal_errors(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()));
    if matches!(cli.command, cmd::Commands::Nomac { .. }) {
        // NoMac uses credentials in URLs as well as headers. Even with -vv, only
        // kd's own diagnostics may reach stderr. Transport traces can include both.
        subscriber
            .with_env_filter(tracing_subscriber::EnvFilter::new(format!("kd={level}")))
            .init();
    } else {
        subscriber.with_max_level(level).init();
    }

    cli.command.run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::filter::LevelFilter;

    #[test]
    fn default_is_info() {
        assert_eq!(resolve_log_level(0, 0).unwrap(), LevelFilter::INFO);
    }

    #[test]
    fn single_verbose_is_debug() {
        assert_eq!(resolve_log_level(1, 0).unwrap(), LevelFilter::DEBUG);
    }

    #[test]
    fn double_verbose_is_trace() {
        assert_eq!(resolve_log_level(2, 0).unwrap(), LevelFilter::TRACE);
    }

    #[test]
    fn single_quiet_is_warn() {
        assert_eq!(resolve_log_level(0, 1).unwrap(), LevelFilter::WARN);
    }

    #[test]
    fn double_quiet_is_error() {
        assert_eq!(resolve_log_level(0, 2).unwrap(), LevelFilter::ERROR);
    }

    #[test]
    fn triple_quiet_is_off() {
        assert_eq!(resolve_log_level(0, 3).unwrap(), LevelFilter::OFF);
    }

    #[test]
    fn verbose_and_quiet_conflicts() {
        assert!(resolve_log_level(1, 1).is_err());
    }
}
