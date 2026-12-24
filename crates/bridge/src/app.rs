//! Wiring of the subcommands.

use crate::camera::ReqwestWhep;
use crate::config::{Config, HaApiMode};
use crate::ha_api::HaApi;
use crate::ha_http::{HaHttp, message_id};
use crate::ha_ws::{HaEvent, WsLink};
use crate::publisher::Publisher;
use crate::service::{Service, now_ms};
use crate::{ha_ws, mqtt};
use ahb_protocol::Request;
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::info;

/// The directive transport selected by `ha.api`. In `websocket` mode the returned link must be
/// handed to [`ha_ws::run`], which executes the commands.
fn build_service(cfg: Config, publisher: Publisher) -> Result<(Service, Option<WsLink>)> {
    let (api, link): (Box<dyn HaApi>, Option<WsLink>) = match cfg.ha.api {
        HaApiMode::Http => (
            Box::new(HaHttp::new(&cfg.ha.url, cfg.tuning.ha_timeout())?),
            None,
        ),
        HaApiMode::Websocket => {
            let callers = cfg
                .callers
                .iter()
                .filter(|(_, c)| c.token_file.is_some())
                .map(|(n, c)| (n.clone(), c.token.expose().to_string()))
                .collect();
            let (api, link) = ha_ws::api_channel(cfg.tuning.ha_timeout(), callers);
            (Box::new(api), Some(link))
        }
    };
    let service = Service::with_api(cfg, publisher, Box::new(ReqwestWhep::new()?), api)?;
    Ok((service, link))
}

/// `run`: the daemon.
pub async fn run(cfg: Config, no_mqtt: bool) -> Result<()> {
    let thing = cfg.thing.clone();
    for name in cfg.callers_without_token() {
        info!("caller {name} has no own token; HA logbook will show the bridge user");
    }
    let (mqtt_tx, mqtt_rx) = mpsc::channel(256);
    let (ha_tx, ha_rx) = mpsc::channel(1024);

    let (publisher, mqtt_handle) = if no_mqtt {
        (Publisher::Stdout { thing }, None)
    } else {
        let (client, task) = mqtt::connect(&thing, &cfg.mqtt()?, mqtt_tx.clone())?;
        (
            Publisher::Mqtt {
                client: client.clone(),
                thing,
            },
            Some((client, task)),
        )
    };

    let (url, token, debounce) = (
        cfg.ha.ws_url(),
        cfg.ha.token.expose().to_string(),
        cfg.tuning.discovery_debounce(),
    );
    let api_mode = cfg.ha.api;
    let (service, link) = build_service(cfg, publisher)?;
    let ws_task = tokio::spawn(ha_ws::run(url, token, debounce, ha_tx, link));
    let service = Arc::new(service);
    info!(
        version = %crate::version(),
        mqtt = !no_mqtt,
        api = ?api_mode,
        "bridge started"
    );
    service.run(ha_rx, mqtt_rx, shutdown_signal()).await;

    info!("shutting down");
    ws_task.abort();
    if let Some((client, task)) = mqtt_handle {
        client.disconnect().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
    drop(mqtt_tx);
    Ok(())
}

/// `request`: runs one request through the normal request path and prints the Response.
pub async fn request(cfg: Config, caller: String, directive_file: &Path) -> Result<()> {
    let text = std::fs::read_to_string(directive_file)
        .with_context(|| format!("reading {}", directive_file.display()))?;
    let value: Value = serde_json::from_str(&text).context("directive file is not JSON")?;
    // accept both `{"directive": {...}}` and the bare directive
    let directive = match value.get("directive") {
        Some(inner) => inner.clone(),
        None => value,
    };
    let thing = cfg.thing.clone();
    let (url, token) = (cfg.ha.ws_url(), cfg.ha.token.expose().to_string());
    let debounce = cfg.tuning.discovery_debounce();
    let (service, link) = build_service(cfg, Publisher::Stdout { thing })?;
    // websocket mode needs the session task; it also delivers the registries
    let (ev_tx, mut ev_rx) = mpsc::channel(1024);
    let session = link.map(|l| {
        tokio::spawn(ha_ws::run(
            url.clone(),
            token.clone(),
            debounce,
            ev_tx,
            Some(l),
        ))
    });
    if crate::service::directive_endpoint(&directive).is_some() {
        // visibility check needs the current exposure
        let registry = if session.is_some() {
            first_registry(&mut ev_rx).await?
        } else {
            ha_ws::fetch_registry(&url, &token).await?
        };
        service.set_registry(registry);
        service.refresh().await?;
    }
    let req = Request {
        v: ahb_protocol::VERSION,
        id: message_id(),
        caller,
        ts: now_ms(),
        directive,
    };
    let response = service.handle_request(req).await;
    println!("{}", serde_json::to_string(&response)?);
    if let Some(task) = session {
        task.abort();
    }
    Ok(())
}

/// Waits for the first registry event of the session task (`request` in websocket mode).
async fn first_registry(rx: &mut mpsc::Receiver<HaEvent>) -> Result<crate::exposure::Registry> {
    let wait = async {
        while let Some(event) = rx.recv().await {
            if let HaEvent::Registry(r) = event {
                return Some(r);
            }
        }
        None
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .context("HA WebSocket did not deliver the registries in time")?
        .context("HA WebSocket session ended")
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}
