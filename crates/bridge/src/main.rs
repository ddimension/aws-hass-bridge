//! aws-hass-bridge: relays Alexa Smart Home requests from AWS IoT Core to Home Assistant.

mod app;
mod aws;
mod camera;
mod config;
mod debounce;
mod doctor;
mod exposure;
mod fsutil;
mod ha_api;
mod ha_http;
mod ha_ws;
mod keygen;
mod mqtt;
mod publisher;
mod report;
mod service;
mod setup;
mod setup_ui;
mod skill;
mod smapi;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use config::Config;
use std::path::PathBuf;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the bridge daemon
    Run(RunArgs),
    /// Run one request through the request path locally and print the Response
    Request(RequestArgs),
    /// Generate an ECDSA P-256 key and a CSR for the IoT thing
    Keygen(KeygenArgs),
    /// Prepare Home Assistant: labels, bridge user and token, checks
    HaSetup(HaSetupArgs),
    /// Read-only checklist of the whole setup
    Doctor(DoctorArgs),
    /// One-time Login with Amazon flow for the Alexa Skill Management API
    SmapiLogin(SmapiArgs),
    /// Create, update and remove the AWS resources (no AWS CLI or OpenTofu needed)
    AwsSetup(aws::cli::Args),
    /// Create and update the Alexa skill through the Skill Management API
    Skill(skill::cli::Args),
    /// Web UI of the setup wizard (add-on ingress panel)
    SetupUi(setup_ui::Args),
}

#[derive(Args)]
struct KeygenArgs {
    /// Directory for key.pem and csr.pem
    #[arg(long)]
    dir: PathBuf,
    /// Certificate subject CN (default: `thing` of --config)
    #[arg(long)]
    cn: Option<String>,
    /// Config to take the default CN from
    #[arg(long)]
    config: Option<PathBuf>,
    /// Replace an existing key (the old one is kept as key.pem.bak-<ts>)
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
struct HaSetupArgs {
    #[command(flatten)]
    config: ConfigArg,
    /// File with an HA admin long-lived token (used only by this command)
    #[arg(long)]
    admin_token_file: PathBuf,
    /// Only report what would be done
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct SmapiArgs {
    /// Login with Amazon client id of the security profile
    #[arg(long)]
    client_id: String,
    /// File with the LWA client secret
    #[arg(long)]
    client_secret_file: PathBuf,
    /// File to write the refresh token to (mode 0600)
    #[arg(long)]
    out: PathBuf,
    /// Local port for the redirect
    #[arg(long, default_value_t = 9090)]
    port: u16,
}

#[derive(Args)]
struct DoctorArgs {
    #[command(flatten)]
    config: ConfigArg,
    /// Skip the IoT connection check (it would disconnect a running bridge with the same client id)
    #[arg(long)]
    skip_mqtt: bool,
}

#[derive(Args)]
struct ConfigArg {
    /// Path to config.toml
    #[arg(long, default_value = "/data/config.toml")]
    config: PathBuf,
}

#[derive(Args)]
struct RunArgs {
    #[command(flatten)]
    config: ConfigArg,
    /// Print outgoing messages as JSON lines on stdout instead of using MQTT
    #[arg(long)]
    no_mqtt: bool,
}

#[derive(Args)]
struct RequestArgs {
    #[command(flatten)]
    config: ConfigArg,
    /// Caller name from the config
    #[arg(long)]
    caller: String,
    /// JSON file with the Alexa directive (bare, or wrapped in {"directive": ...})
    #[arg(long)]
    directive: PathBuf,
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    if std::env::var("LOG_FORMAT").is_ok_and(|f| f == "json") {
        builder.json().init();
    } else {
        builder.init();
    }
}

fn load(arg: &ConfigArg) -> Result<Config> {
    Config::load(&arg.config).with_context(|| format!("config {}", arg.config.display()))
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    init_logging();
    // one pure-Rust provider for all TLS users (WebSocket, MQTT)
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    provider
        .install_default()
        .map_err(|_| anyhow::anyhow!("a TLS crypto provider is already installed"))?;
    match cli.command {
        Command::Run(a) => app::run(load(&a.config)?, a.no_mqtt).await?,
        Command::Request(a) => app::request(load(&a.config)?, a.caller, &a.directive).await?,
        Command::Keygen(a) => {
            let cn = match (a.cn, a.config) {
                (Some(cn), _) => cn,
                (None, Some(path)) => {
                    Config::read(&path)
                        .with_context(|| format!("config {}", path.display()))?
                        .thing
                }
                (None, None) => anyhow::bail!("--cn or --config is required"),
            };
            keygen::print(&keygen::run(&a.dir, &cn, a.force)?);
        }
        Command::HaSetup(a) => {
            let cfg = Config::read(&a.config.config)
                .with_context(|| format!("config {}", a.config.config.display()))?;
            let report = setup::run(cfg, &a.admin_token_file, a.dry_run).await?;
            return Ok(report.exit_code());
        }
        Command::Doctor(a) => {
            return Ok(doctor::run(&a.config.config, a.skip_mqtt).await.exit_code());
        }
        Command::SmapiLogin(a) => {
            let secret = config::read_token(&a.client_secret_file).context("client secret")?;
            let http = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()?;
            smapi::run(&a.client_id, secret.expose(), &a.out, a.port, &http).await?;
        }
        Command::AwsSetup(a) => return aws::cli::run(a).await,
        Command::Skill(a) => return skill::cli::run(a).await,
        Command::SetupUi(a) => return setup_ui::run(a).await,
    }
    Ok(ExitCode::SUCCESS)
}

/// Bridge version, with the git commit when built via `make` (`AHB_GIT`).
pub fn version() -> String {
    match option_env!("AHB_GIT") {
        Some(g) if !g.is_empty() => format!("{}+{g}", env!("CARGO_PKG_VERSION")),
        _ => env!("CARGO_PKG_VERSION").to_string(),
    }
}
