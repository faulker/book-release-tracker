//! Command-line interface definition. See `main.rs` for dispatch.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// book-release-tracker: watches Audiobookshelf series and alerts on new or
/// upcoming releases via dashboard, ntfy, and email.
#[derive(Debug, Parser)]
#[command(name = "book-release-tracker", version, about)]
pub struct Cli {
    /// Path to the config file. Also settable via `BRT_CONFIG_PATH`; the flag
    /// wins over the env var.
    #[arg(
        long,
        env = "BRT_CONFIG_PATH",
        global = true,
        default_value = "./config.toml"
    )]
    pub config: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

/// Top-level subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run a single check and exit (cron-friendly: 0 ok, 1 partial, 2 failed).
    Check {
        /// Only check series without a book scheduled for a future release
        /// date; series whose next release is already known are skipped.
        #[arg(long)]
        partial: bool,
    },
    /// Run continuously: periodic checks plus the web dashboard.
    Daemon,
    /// Check GitHub for a newer release and install it over this binary.
    Update {
        /// Only report whether an update is available; don't install it.
        #[arg(long)]
        check: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses args with an explicit env lookup so tests don't race on the
    /// process environment.
    fn parse(args: &[&str], env: Option<&str>) -> Cli {
        // SAFETY: these tests run serially via the shared lock below.
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            match env {
                Some(v) => std::env::set_var("BRT_CONFIG_PATH", v),
                None => std::env::remove_var("BRT_CONFIG_PATH"),
            }
        }
        let cli = Cli::try_parse_from(args).unwrap();
        unsafe { std::env::remove_var("BRT_CONFIG_PATH") };
        cli
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn defaults_to_local_config_toml() {
        let cli = parse(&["brt", "check"], None);
        assert_eq!(cli.config, PathBuf::from("./config.toml"));
    }

    #[test]
    fn config_flag_sets_path() {
        let cli = parse(&["brt", "--config", "/data/config.toml", "daemon"], None);
        assert_eq!(cli.config, PathBuf::from("/data/config.toml"));
    }

    #[test]
    fn env_var_sets_path() {
        let cli = parse(&["brt", "daemon"], Some("/env/config.toml"));
        assert_eq!(cli.config, PathBuf::from("/env/config.toml"));
    }

    #[test]
    fn flag_wins_over_env_var() {
        let cli = parse(
            &["brt", "--config", "/flag/config.toml", "check"],
            Some("/env/config.toml"),
        );
        assert_eq!(cli.config, PathBuf::from("/flag/config.toml"));
    }

    #[test]
    fn update_parses_check_flag() {
        let cli = parse(&["brt", "update"], None);
        assert!(matches!(cli.command, Command::Update { check: false }));
        let cli = parse(&["brt", "update", "--check"], None);
        assert!(matches!(cli.command, Command::Update { check: true }));
    }
}
