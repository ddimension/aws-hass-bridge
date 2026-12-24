//! Alexa Smart Home skill endpoint of aws-hass-bridge (AWS Lambda, `provided.al2023`, arm64).
//! See `docs/lambda.md`.

mod alexa;
mod attr;
mod aws;
mod env;
mod events;
mod sigv4;
#[cfg(test)]
mod testutil;

use env::{Config, Ctx};
use lambda_runtime::{LambdaEvent, service_fn};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::OnceCell;
use tracing::{error, warn};

/// Simple string error (no secrets in messages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    pub fn new(m: impl Into<String>) -> Self {
        Error(m.into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<Error> for lambda_runtime::Diagnostic {
    fn from(e: Error) -> Self {
        e.0.into()
    }
}

pub fn now_ms_system() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

type RealCtx = Ctx<aws::AwsClient, aws::WebClient>;

static CTX: OnceCell<RealCtx> = OnceCell::const_new();

fn build_ctx() -> Result<RealCtx, Error> {
    let cfg = Config::from_env()?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| Error::new(e.to_string()))?;
    let aws = aws::AwsClient::from_env(http.clone(), &cfg.table, &cfg.iot_endpoint)?;
    Ok(Ctx::new(
        cfg,
        aws,
        aws::WebClient { http },
        Box::new(now_ms_system),
    ))
}

async fn handler(ev: LambdaEvent<Value>) -> Result<Value, Error> {
    let ctx = CTX
        .get_or_try_init(|| async { build_ctx() })
        .await
        .inspect_err(|e| error!(reason = %e, "initialisation failed"))?;
    let event = ev.payload;
    match events::classify(&event) {
        events::Kind::Alexa => Ok(alexa::handle(ctx, event).await),
        events::Kind::IotState | events::Kind::IotDiscovery => {
            events::handle_iot(ctx, event)
                .await
                .inspect_err(|e| error!(reason = %e, "processing IoT event failed"))?;
            Ok(json!({}))
        }
        events::Kind::Unknown => {
            warn!("unrecognised event ignored");
            Ok(json!({}))
        }
    }
}

fn init_logging() {
    let level = std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".into());
    let filter = tracing_subscriber::EnvFilter::try_new(&level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_env_filter(filter)
        .with_target(false)
        .with_current_span(false)
        .without_time()
        .with_ansi(false)
        .init();
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), lambda_runtime::Error> {
    init_logging();
    // one pure-Rust TLS provider (same as the bridge)
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    if provider.install_default().is_err() {
        warn!("a TLS crypto provider was already installed");
    }
    lambda_runtime::run(service_fn(handler)).await
}
