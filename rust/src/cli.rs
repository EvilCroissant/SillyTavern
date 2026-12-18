use std::{ffi::OsString, net::IpAddr, path::PathBuf};

use clap::{Parser, Subcommand};

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Create the configuration and data directory without starting the server.
    Init,
    /// Enable an existing account and read its new password from stdin.
    Recover { handle: String },
    /// Install or update native server plugins.
    Plugins {
        #[arg(required = true, num_args = 1.., value_name = "install <git-url> | update")]
        arguments: Vec<OsString>,
    },
}

#[derive(Parser)]
#[command(version, about = "SillyTavern Rust server", args_override_self = true)]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
    /// Check the server heartbeat and exit.
    #[arg(long)]
    pub(crate) healthcheck: bool,
    /// Report readiness to the desktop launcher and stop when it closes stdin.
    #[arg(long)]
    pub(crate) desktop: bool,
    #[arg(long, global = true, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) global: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) browser_launch_enabled: Option<bool>,
    #[arg(long)]
    pub(crate) browser_launch_hostname: Option<String>,
    #[arg(long, allow_negative_numbers = true)]
    pub(crate) browser_launch_port: Option<f64>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) browser_launch_avoid_localhost: Option<bool>,
    #[arg(long)]
    pub(crate) port: Option<u16>,
    #[arg(long, global = true)]
    pub(crate) data_root: Option<PathBuf>,
    #[arg(long, global = true)]
    pub(crate) config_path: Option<PathBuf>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) listen: Option<bool>,
    #[arg(long)]
    pub(crate) host: Option<IpAddr>,
    #[arg(long)]
    pub(crate) listen_address_ipv4: Option<String>,
    #[arg(long)]
    pub(crate) listen_address_ipv6: Option<String>,
    #[arg(long, value_parser = ["true", "false", "auto"])]
    pub(crate) enable_ipv4: Option<String>,
    #[arg(long, value_parser = ["true", "false", "auto"])]
    pub(crate) enable_ipv6: Option<String>,
    #[arg(long)]
    pub(crate) heartbeat_interval: Option<f64>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) enable_keep_alive: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) dns_prefer_ipv6: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) request_proxy_enabled: Option<bool>,
    #[arg(long)]
    pub(crate) request_proxy_url: Option<String>,
    #[arg(long, num_args = 1..)]
    pub(crate) request_proxy_bypass: Option<Vec<String>>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) whitelist: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) basic_auth_mode: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) cors_proxy: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) disable_csrf: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true", action = clap::ArgAction::Set)]
    pub(crate) ssl: Option<bool>,
    #[arg(long)]
    pub(crate) cert_path: Option<OsString>,
    #[arg(long)]
    pub(crate) key_path: Option<OsString>,
    #[arg(long)]
    pub(crate) key_passphrase: Option<String>,
    #[arg(long)]
    pub(crate) bundle: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_live_configuration_and_rejects_removed_options() {
        let args = Args::try_parse_from([
            "server",
            "--port",
            "0",
            "--listen",
            "--browser-launch-enabled",
            "false",
        ])
        .unwrap();
        assert_eq!(args.port, Some(0));
        assert_eq!(args.listen, Some(true));
        assert_eq!(args.browser_launch_enabled, Some(false));
        for flag in [
            "--configPath",
            "--browserLaunchEnabled",
            "--autorun",
            "--autorunHostname",
            "--autorunPortOverride",
            "--avoidLocalhost",
        ] {
            assert!(Args::try_parse_from(["server", flag]).is_err());
        }
        assert!(Args::try_parse_from(["server", "--port", "65536"]).is_err());
    }
}
