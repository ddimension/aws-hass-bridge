//! `doctor`: read-only checklist of the whole bridge setup.

use crate::config::{Config, HaApiMode, MqttSettings, read_token};
use crate::exposure::{self, Registry};
use crate::fsutil::mode_of;
use crate::ha_http::{HaError, HaHttp, discover_directive};
use crate::ha_ws::{CMD_INFO, Conn, current_user_id, directive_command};
use crate::mqtt;
use crate::report::Report;
use crate::setup::{check_rest_token, http_client};
use ahb_protocol::req_filter;
use anyhow::{Result, anyhow};
use rumqttc::{AsyncClient, Event, Packet, QoS};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MQTT_TIMEOUT: Duration = Duration::from_secs(10);
const CERT_WARN_DAYS: i64 = 30;

/// `skip_mqtt`: do not connect to IoT Core. A second connection with the thing's client id kicks the
/// running bridge off, so a check next to a live bridge (the setup UI) must skip it.
pub async fn run(config_path: &Path, skip_mqtt: bool) -> Report {
    let mut r = Report::default();
    let cfg = match Config::read(config_path) {
        Ok(c) => {
            r.ok(format!("config {} parses", config_path.display()));
            c
        }
        Err(e) => {
            r.fail(format!("config {}: {e:#}", config_path.display()));
            return r;
        }
    };
    files(&cfg, &mut r);
    if let Some(cert) = &cfg.cert {
        certificate(cert, cfg.key.as_deref(), &mut r);
    }
    home_assistant(&cfg, &mut r).await;
    if skip_mqtt {
        r.ok("MQTT check skipped (--skip-mqtt): a second connection with the thing's client id would disconnect the running bridge");
    } else {
        mqtt_check(&cfg, &mut r).await;
    }
    r
}

fn check_file(path: &Path, what: &str, secret: bool, r: &mut Report) {
    match mode_of(path) {
        None => r.fail(format!("{what} {} does not exist", path.display())),
        Some(m) if secret && m & 0o077 != 0 => r.warn(format!(
            "{what} {} is readable by group/others (mode {m:o}); chmod 600",
            path.display()
        )),
        Some(_) => r.ok(format!("{what} {} exists", path.display())),
    }
}

fn files(cfg: &Config, r: &mut Report) {
    check_file(&cfg.ha.token_file, "bridge token file", true, r);
    for (name, c) in &cfg.callers {
        match &c.token_file {
            Some(f) => check_file(f, &format!("caller {name} token file"), true, r),
            None => r.warn(format!(
                "caller {name} has no own token; HA logbook shows the bridge user"
            )),
        }
    }
    if let Some(c) = &cfg.cert {
        check_file(c, "certificate", false, r);
    }
    if let Some(k) = &cfg.key {
        check_file(k, "private key", true, r);
    }
}

/// Days until `not_after` (negative if expired).
pub fn days_left(not_after_unix: i64, now_unix: i64) -> i64 {
    (not_after_unix - now_unix).div_euclid(86_400)
}

fn certificate(cert: &Path, key: Option<&Path>, r: &mut Report) {
    let Ok(pem) = std::fs::read(cert) else {
        return; // reported by files()
    };
    let parsed = x509_parser::pem::parse_x509_pem(&pem)
        .map_err(|e| anyhow!("{e}"))
        .and_then(|(_, p)| {
            let c = p.parse_x509().map_err(|e| anyhow!("{e}"))?;
            Ok((
                c.subject().to_string(),
                c.validity().not_after.to_string(),
                c.validity().not_after.timestamp(),
            ))
        });
    match parsed {
        Err(e) => r.fail(format!(
            "certificate {} is not parsable: {e}",
            cert.display()
        )),
        Ok((subject, not_after, ts)) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let days = days_left(ts, now);
            let text = format!("certificate subject {subject}, notAfter {not_after} ({days} days)");
            if ts < now {
                r.fail(format!("{text}: EXPIRED"));
            } else if days < CERT_WARN_DAYS {
                r.warn(format!("{text}: expires soon"));
            } else {
                r.ok(text);
            }
        }
    }
    if let Some(key) = key.filter(|k| k.exists()) {
        let settings = MqttSettings {
            endpoint: "",
            cert,
            key,
        };
        match mqtt::tls_config(&settings) {
            Ok(_) => r.ok("certificate matches the private key"),
            Err(e) => r.fail(format!("certificate and key: {e:#}")),
        }
    }
}

async fn home_assistant(cfg: &Config, r: &mut Report) {
    let token = match read_token(&cfg.ha.token_file) {
        Ok(t) => t,
        Err(e) => {
            r.fail(format!("bridge token: {e:#}; HA checks skipped"));
            return;
        }
    };
    let Ok(client) = http_client() else {
        r.fail("HTTP client could not be created");
        return;
    };
    match check_rest_token(&client, &cfg.ha.url, token.expose()).await {
        Ok(()) => r.ok(format!(
            "HA reachable at {}, bridge token valid",
            cfg.ha.url
        )),
        Err(e) => {
            r.fail(format!("HA bridge token: {e}"));
            return;
        }
    }
    let registry = match ws_registry(&cfg.ha.ws_url(), token.expose()).await {
        Ok(reg) => {
            r.ok(format!(
                "HA WebSocket authenticated, registries loaded ({} labels, {} labelled entities)",
                reg.labels.len(),
                reg.entity_labels.len()
            ));
            reg
        }
        Err(e) => {
            r.fail(format!(
                "HA WebSocket: {e:#} (the bridge user must be an admin)"
            ));
            return;
        }
    };
    for label in exposure::unknown_labels(cfg, &Default::default(), &registry) {
        r.warn(format!(
            "label \"{label}\" does not exist in HA; run ha-setup"
        ));
    }
    callers(cfg, &client, r).await;

    let Ok(http) = HaHttp::new(&cfg.ha.url, Duration::from_secs(10)) else {
        return;
    };
    let discovered = match cfg.ha.api {
        HaApiMode::Http => http
            .post_directive(token.expose(), &discover_directive())
            .await
            .map_err(|e| e.to_string()),
        HaApiMode::Websocket => {
            r.ok("ha.api = \"websocket\": directives go through the aws_hass_bridge integration");
            integration(cfg, token.expose(), r).await;
            bridge_sensor(&client, &cfg.ha.url, token.expose(), r).await;
            ws_discover(&cfg.ha.ws_url(), token.expose()).await
        }
    };
    match discovered {
        Err(e) => r.fail(format!("Alexa Discover: {e}")),
        Ok(resp) => {
            let eps = resp
                .pointer("/event/payload/endpoints")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            // linked callers assigned in HA count like config callers (as in the running bridge)
            let linked = match cfg.ha.api {
                HaApiMode::Websocket => {
                    match linked_callers(&cfg.ha.ws_url(), token.expose()).await {
                        Ok(l) => l,
                        Err(e) => {
                            r.warn(format!(
                                "aws_hass_bridge/callers: {e:#}; linked callers not counted"
                            ));
                            Default::default()
                        }
                    }
                }
                HaApiMode::Http => Default::default(),
            };
            let exp = exposure::compute(&eps, &registry, cfg, &linked);
            r.ok(format!(
                "Discover works: HA offers {} endpoints, {} exposed",
                eps.len(),
                exp.endpoints.len()
            ));
            for (name, c) in &linked {
                let n = exp.visibility.values().filter(|v| v.contains(name)).count();
                let text = format!(
                    "linked caller {name} ({}) sees {n} endpoints",
                    c.name.as_deref().unwrap_or("?")
                );
                if n == 0 { r.warn(text) } else { r.ok(text) }
            }
            for name in cfg.callers.keys() {
                let n = exp.visibility.values().filter(|v| v.contains(name)).count();
                let text = format!("caller {name} sees {n} endpoints");
                if n == 0 {
                    r.warn(text);
                } else {
                    r.ok(text);
                }
            }
        }
    }
    if cfg.ha.api == HaApiMode::Websocket {
        yaml_endpoint(&http, token.expose(), r).await;
    }
}

/// State of `binary_sensor.aws_bridge` (the integration's heartbeat sensor): shows whether the
/// running bridge is online, without touching IoT.
async fn bridge_sensor(client: &reqwest::Client, base: &str, token: &str, r: &mut Report) {
    let url = format!(
        "{}/api/states/binary_sensor.aws_bridge",
        base.trim_end_matches('/')
    );
    match client.get(url).bearer_auth(token).send().await {
        Ok(resp) if resp.status().as_u16() == 200 => {
            let v: Value = resp.json().await.unwrap_or(Value::Null);
            let state = v["state"].as_str().unwrap_or("?");
            let text = format!(
                "binary_sensor.aws_bridge is {state} (last changed {})",
                v["last_changed"].as_str().unwrap_or("?")
            );
            if state == "on" { r.ok(text) } else { r.warn(text) }
        }
        Ok(resp) if resp.status().as_u16() == 404 => r.warn(
            "binary_sensor.aws_bridge does not exist (integration not configured, or the bridge never sent a heartbeat)",
        ),
        Ok(resp) => r.warn(format!("binary_sensor.aws_bridge: HA answered HTTP {}", resp.status().as_u16())),
        Err(e) => r.warn(format!("binary_sensor.aws_bridge: {}", e.without_url())),
    }
}

/// Oldest integration this bridge is meant for (`aws_hass_bridge/status` with one `status` object).
const MIN_INTEGRATION: &str = "0.8.0";

/// `a >= b` for dotted numeric versions ("0.6.1"); unparsable parts count as 0.
fn version_at_least(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> { v.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    parts(a) >= parts(b)
}

/// Callers assigned in HA (`aws_hass_bridge/callers`).
async fn linked_callers(url: &str, token: &str) -> anyhow::Result<crate::exposure::Linked> {
    Conn::open(url, token).await?.load_callers().await
}

/// `aws_hass_bridge/info`: the integration is installed and configured; callers resolve.
async fn integration(cfg: &Config, token: &str, r: &mut Report) {
    let url = cfg.ha.ws_url();
    let info = match Conn::open(&url, token).await {
        Ok(mut c) => c.call(json!({"type": CMD_INFO})).await,
        Err(e) => Err(e),
    };
    match info {
        Err(e) => r.fail(format!(
            "{CMD_INFO}: {e:#} (install and configure the aws_hass_bridge integration, see ha-integration/README.md)"
        )),
        Ok(v) => {
            let version = v["version"].as_str().unwrap_or("?");
            r.ok(format!(
                "aws_hass_bridge integration {version}, expose mode {}, {} exposed entities, locale {}",
                v["expose_mode"].as_str().unwrap_or("?"),
                v["exposed_count"]
                    .as_u64()
                    .map_or_else(|| "?".to_string(), |n| n.to_string()),
                v["locale"].as_str().unwrap_or("?")
            ));
            if !version_at_least(version, MIN_INTEGRATION) {
                r.warn(format!(
                    "integration {version} is older than {MIN_INTEGRATION} (needed: it decides the exposure, options expose_mode / exposed_entities); update it"
                ));
            }
        }
    }
    for (name, c) in &cfg.callers {
        let Some(file) = &c.token_file else { continue };
        let Ok(t) = read_token(file) else { continue };
        match tokio::time::timeout(Duration::from_secs(10), current_user_id(&url, t.expose())).await
        {
            Ok(Ok(_)) => r.ok(format!(
                "caller {name}: HA user id resolves (auth/current_user)"
            )),
            Ok(Err(e)) => r.fail(format!("caller {name}: auth/current_user: {e:#}")),
            Err(_) => r.fail(format!("caller {name}: auth/current_user timed out")),
        }
    }
}

/// Discover through the integration, as the running bridge does.
async fn ws_discover(base: &str, token: &str) -> std::result::Result<Value, String> {
    let mut c = Conn::open(base, token)
        .await
        .map_err(|e| format!("{e:#}"))?;
    c.call(directive_command(&discover_directive(), None))
        .await
        .map_err(|e| format!("{e:#}"))
}

/// In websocket mode the YAML `alexa:` block is not needed any more: tell the user.
async fn yaml_endpoint(http: &HaHttp, token: &str, r: &mut Report) {
    match http.post_directive(token, &discover_directive()).await {
        Err(HaError::Status(404)) => r.ok("HA has no /api/alexa/smart_home endpoint (no `alexa:` YAML)"),
        Err(HaError::Unreachable(_)) => {}
        Err(_) | Ok(_) => r.warn(
            "HA still serves /api/alexa/smart_home: the `alexa:` block in configuration.yaml is no longer needed, remove it",
        ),
    }
}

async fn ws_registry(base: &str, token: &str) -> Result<Registry> {
    Conn::open(base, token).await?.load_registry().await
}

async fn callers(cfg: &Config, client: &reqwest::Client, r: &mut Report) {
    for (name, c) in &cfg.callers {
        let Some(file) = &c.token_file else { continue };
        match read_token(file) {
            Err(e) => r.fail(format!("caller {name} token: {e:#}")),
            Ok(t) => match check_rest_token(client, &cfg.ha.url, t.expose()).await {
                Ok(()) => r.ok(format!("caller {name} token authenticates")),
                Err(e) => r.fail(format!("caller {name} token: {e}")),
            },
        }
    }
}

async fn mqtt_check(cfg: &Config, r: &mut Report) {
    let Ok(settings) = cfg.mqtt() else {
        r.warn("MQTT check skipped (iot_endpoint, cert and key not all set)");
        return;
    };
    match tokio::time::timeout(MQTT_TIMEOUT, mqtt_roundtrip(&cfg.thing, &settings)).await {
        Err(_) => r.fail(format!(
            "MQTT {}: no SubAck within {MQTT_TIMEOUT:?}",
            settings.endpoint
        )),
        Ok(Err(e)) => r.fail(format!("MQTT {}: {e:#}", settings.endpoint)),
        Ok(Ok((connect, sub))) => r.ok(format!(
            "MQTT {}: connected in {} ms, subscription {} acknowledged after {} ms",
            settings.endpoint,
            connect.as_millis(),
            req_filter(&cfg.thing),
            sub.as_millis()
        )),
    }
}

async fn mqtt_roundtrip(thing: &str, settings: &MqttSettings<'_>) -> Result<(Duration, Duration)> {
    let opts = mqtt::options(thing, settings)?;
    let (client, mut eventloop) = AsyncClient::new(opts, 10);
    let start = Instant::now();
    let mut connected = None;
    loop {
        match eventloop.poll().await.map_err(|e| anyhow!("{e}"))? {
            Event::Incoming(Packet::ConnAck(_)) => {
                connected = Some(start.elapsed());
                client
                    .subscribe(req_filter(thing), QoS::AtLeastOnce)
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
            }
            Event::Incoming(Packet::SubAck(ack)) => {
                let done = start.elapsed();
                let rejected = ack
                    .return_codes
                    .iter()
                    .any(|c| matches!(c, rumqttc::SubscribeReasonCode::Failure));
                let _ = client.disconnect().await;
                let _ = tokio::time::timeout(Duration::from_secs(1), async {
                    while eventloop.poll().await.is_ok() {}
                })
                .await;
                if rejected {
                    return Err(anyhow!("subscription rejected (check the IoT policy)"));
                }
                return Ok((connected.unwrap_or(done), done - connected.unwrap_or(done)));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_version_compare() {
        assert!(version_at_least("0.6.1", "0.6.1"));
        assert!(version_at_least("0.10.0", "0.6.1"));
        assert!(!version_at_least("0.5.1", "0.6.1"));
        assert!(!version_at_least("?", "0.6.1"));
    }

    #[test]
    fn day_math() {
        assert_eq!(days_left(86_400 * 10 + 5, 0), 10);
        assert_eq!(days_left(86_400 * 10 - 1, 0), 9);
        assert!(days_left(0, 100) < 0);
    }
}
