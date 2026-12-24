//! `ha-setup`: idempotent preparation of Home Assistant (labels, bridge user and token, checks).

use crate::config::{Config, HaApiMode as HaApi, read_token};
use crate::exposure::Registry;
use crate::fsutil::{random_alnum, write_secret};
use crate::ha_http::{HaError, HaHttp, discover_directive};
use crate::ha_ws::Conn;
use crate::report::Report;
use ahb_protocol::endpoint_to_entity;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

/// Printed when HA lacks the YAML endpoint.
const HINT: &str = "HINT: alternatively install the optional aws_hass_bridge integration (ha-integration/README.md)\n      and set ha.api = \"websocket\"; then `alexa:` is not needed in configuration.yaml.";

const BRIDGE_USER: &str = "aws-hass-bridge";
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

pub fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().timeout(HTTP_TIMEOUT).build()?)
}

/// `GET /api/` with the token: `Ok(())` if HA accepts it.
pub async fn check_rest_token(
    client: &reqwest::Client,
    base: &str,
    token: &str,
) -> std::result::Result<(), String> {
    let resp = client
        .get(format!("{}/api/", base.trim_end_matches('/')))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    match resp.status().as_u16() {
        200 => Ok(()),
        401 => Err("rejected by HA (HTTP 401)".into()),
        s => Err(format!("HA answered HTTP {s}")),
    }
}

/// Reads a token file if present; `None` if missing or empty.
fn existing_token(path: &Path) -> Option<String> {
    read_token(path).ok().map(|s| s.expose().to_string())
}

pub async fn run(cfg: Config, admin_token_file: &Path, dry_run: bool) -> Result<Report> {
    let mut r = Report::default();
    let admin = read_token(admin_token_file).context("admin token")?;
    let url = cfg.ha.ws_url();
    let mut ws = match Conn::open(&url, admin.expose()).await {
        Ok(c) => c,
        Err(e) => {
            r.fail(format!("HA WebSocket with the admin token: {e:#}"));
            return Ok(r);
        }
    };
    r.ok("HA WebSocket authenticated with the admin token");
    let client = http_client()?;

    // a) labels
    // ws mode: the integration's options decide the exposure, no expose label needed
    let mut wanted: BTreeSet<&str> = BTreeSet::new();
    if cfg.ha.api != HaApi::Websocket {
        wanted.insert(cfg.ha.expose_label.as_str());
    }
    for c in cfg.callers.values() {
        wanted.extend(c.labels.iter().flatten().map(String::as_str));
    }
    let existing = ws
        .call(json!({"type": "config/label_registry/list"}))
        .await?;
    let names: BTreeSet<&str> = existing
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str())
        .collect();
    for label in wanted {
        if names.contains(label) {
            r.ok(format!("label \"{label}\" exists"));
        } else if dry_run {
            r.create(format!("label \"{label}\" (dry run, not created)"));
        } else {
            match ws
                .call(json!({"type": "config/label_registry/create", "name": label}))
                .await
            {
                Ok(_) => r.create(format!("label \"{label}\" created")),
                Err(e) => r.fail(format!("label \"{label}\": {e:#}")),
            }
        }
    }

    // b) bridge token
    let bridge_token = ensure_bridge_token(&cfg, &mut ws, &client, dry_run, &mut r).await;

    // c) caller tokens
    for (name, c) in &cfg.callers {
        let Some(file) = &c.token_file else {
            r.ok(format!(
                "caller {name} uses the bridge token (no token_file)"
            ));
            continue;
        };
        match existing_token(file) {
            Some(t) => match check_rest_token(&client, &cfg.ha.url, &t).await {
                Ok(()) => r.ok(format!("caller {name} token authenticates")),
                Err(e) => r.fail(format!("caller {name} token {}: {e}", file.display())),
            },
            None => r.warn(format!(
                "caller {name}: create a long-lived token as user {name} in HA profile -> Security and save it to {}",
                file.display()
            )),
        }
    }

    // d) Alexa endpoint
    match bridge_token {
        Some(token) => alexa_check(&cfg, &mut ws, &token, &mut r).await?,
        None => r.warn("Alexa endpoint check skipped (no bridge token yet)"),
    }
    Ok(r)
}

/// b): returns a working bridge token, or `None` (dry run / failure).
async fn ensure_bridge_token(
    cfg: &Config,
    admin: &mut Conn,
    client: &reqwest::Client,
    dry_run: bool,
    r: &mut Report,
) -> Option<String> {
    let file = &cfg.ha.token_file;
    if let Some(t) = existing_token(file)
        && Conn::open(&cfg.ha.ws_url(), &t).await.is_ok()
    {
        r.ok(format!("bridge token {} authenticates", file.display()));
        return Some(t);
    }
    if dry_run {
        r.create(format!(
            "bridge user {BRIDGE_USER} and token in {} (dry run, not created)",
            file.display()
        ));
        return None;
    }
    match create_bridge_token(cfg, admin, client).await {
        Ok(t) => {
            if let Err(e) = write_secret(file, t.as_bytes()) {
                r.fail(format!("writing {}: {e:#}", file.display()));
                return None;
            }
            r.create(format!(
                "bridge token for user {BRIDGE_USER} written to {} (mode 0600)",
                file.display()
            ));
            Some(t)
        }
        Err(e) => {
            r.fail(format!("bridge user/token: {e:#}"));
            None
        }
    }
}

async fn create_bridge_token(
    cfg: &Config,
    admin: &mut Conn,
    client: &reqwest::Client,
) -> Result<String> {
    let users = admin.call(json!({"type": "config/auth/list"})).await?;
    let found = users
        .as_array()
        .into_iter()
        .flatten()
        .find(|u| u["name"] == BRIDGE_USER);
    let password = random_alnum(32)?;
    let (user_id, has_credentials) = match found {
        Some(u) => (
            u["id"]
                .as_str()
                .ok_or_else(|| anyhow!("user entry without id"))?
                .to_string(),
            u["credentials"].as_array().is_some_and(|c| !c.is_empty()),
        ),
        None => {
            let created = admin
                .call(json!({
                    "type": "config/auth/create",
                    "name": BRIDGE_USER,
                    "group_ids": ["system-admin"],
                    "local_only": true
                }))
                .await?;
            let id = created["user"]["id"]
                .as_str()
                .ok_or_else(|| anyhow!("HA did not return the new user id"))?;
            (id.to_string(), false)
        }
    };
    let command = if has_credentials {
        "config/auth_provider/homeassistant/admin_change_password"
    } else {
        "config/auth_provider/homeassistant/create"
    };
    let mut cmd = json!({"type": command, "user_id": user_id, "password": password});
    if !has_credentials {
        cmd["username"] = BRIDGE_USER.into();
    }
    admin.call(cmd).await?;

    let access = login(client, &cfg.ha.url, BRIDGE_USER, &password).await?;
    let mut as_bridge = Conn::open(&cfg.ha.ws_url(), &access).await?;
    let token = as_bridge
        .call(json!({
            "type": "auth/long_lived_access_token",
            "client_name": BRIDGE_USER,
            "lifespan": 3650
        }))
        .await?;
    token
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("HA did not return a token"))
}

/// HTTP login flow of the `homeassistant` auth provider; returns a short-lived access token.
async fn login(
    client: &reqwest::Client,
    base: &str,
    username: &str,
    password: &str,
) -> Result<String> {
    let base = base.trim_end_matches('/');
    let client_id = format!("{base}/");
    let flow: Value = client
        .post(format!("{base}/auth/login_flow"))
        .json(&json!({
            "client_id": client_id,
            "handler": ["homeassistant", null],
            "redirect_uri": client_id
        }))
        .send()
        .await
        .map_err(|e| anyhow!("login flow: {}", e.without_url()))?
        .json()
        .await
        .context("login flow answer")?;
    let flow_id = flow["flow_id"]
        .as_str()
        .ok_or_else(|| anyhow!("login flow did not start"))?;
    let step: Value = client
        .post(format!("{base}/auth/login_flow/{flow_id}"))
        .json(&json!({"client_id": client_id, "username": username, "password": password}))
        .send()
        .await
        .map_err(|e| anyhow!("login step: {}", e.without_url()))?
        .json()
        .await
        .context("login step answer")?;
    let Some(code) = step["result"].as_str() else {
        bail!(
            "login did not succeed (type {}, errors {})",
            step["type"],
            step["errors"]
        );
    };
    let tokens: Value = client
        .post(format!("{base}/auth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", client_id.as_str()),
        ])
        .send()
        .await
        .map_err(|e| anyhow!("token exchange: {}", e.without_url()))?
        .json()
        .await
        .context("token answer")?;
    tokens["access_token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("token exchange failed ({})", tokens["error"]))
}

/// Domains of an entity id list, sorted and unique.
pub fn domains(entities: &[String]) -> Vec<String> {
    entities
        .iter()
        .filter_map(|e| e.split_once('.').map(|(d, _)| d.to_string()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub fn yaml_snippet(domains: &[String]) -> String {
    let mut s = String::from("alexa:\n  smart_home:\n    filter:\n      include_domains:\n");
    for d in domains {
        s.push_str(&format!("        - {d}\n"));
    }
    s
}

/// Entities with the expose label in the registry.
pub fn labelled_entities(reg: &Registry, label: &str) -> Vec<String> {
    let Some(id) = reg.labels.get(label) else {
        return vec![];
    };
    let mut v: Vec<String> = reg
        .entity_labels
        .iter()
        .filter(|(_, l)| l.contains(id))
        .map(|(e, _)| e.clone())
        .collect();
    v.sort();
    v
}

async fn alexa_check(cfg: &Config, ws: &mut Conn, token: &str, r: &mut Report) -> Result<()> {
    let labels = ws
        .call(json!({"type": "config/label_registry/list"}))
        .await?;
    let entities = ws
        .call(json!({"type": "config/entity_registry/list"}))
        .await?;
    let registry = Registry::from_ha(&labels, &entities);
    let labelled = labelled_entities(&registry, &cfg.ha.expose_label);

    let http = HaHttp::new(&cfg.ha.url, HTTP_TIMEOUT)?;
    match http.post_directive(token, &discover_directive()).await {
        Err(HaError::Status(404)) if cfg.ha.api == HaApi::Websocket => {
            r.ok("HA has no Alexa smart_home endpoint (HTTP 404), as expected for ha.api = \"websocket\"");
            r.ok("check the aws_hass_bridge integration with `doctor`");
        }
        Err(HaError::Status(404)) => {
            r.warn("HA has no Alexa smart_home endpoint (HTTP 404); add this to configuration.yaml and restart HA");
            println!("{HINT}");
            let mut doms = domains(&labelled);
            if doms.is_empty() {
                r.warn(format!(
                    "no entity carries the label \"{}\" yet; adjust include_domains to the domains you will label",
                    cfg.ha.expose_label
                ));
                doms = vec!["light".into(), "switch".into()];
            }
            println!("{}", yaml_snippet(&doms));
            println!("(a restart of Home Assistant is needed for `alexa:` to take effect)");
        }
        Err(e) => r.fail(format!("Alexa Discover: {e}")),
        Ok(resp) => {
            let eps = resp
                .pointer("/event/payload/endpoints")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            r.ok(format!(
                "HA Alexa endpoint works ({} endpoints discovered)",
                eps.len()
            ));
            let discovered: BTreeSet<String> = eps
                .iter()
                .filter_map(|e| e["endpointId"].as_str().map(endpoint_to_entity))
                .collect();
            for e in labelled.iter().filter(|e| !discovered.contains(*e)) {
                r.warn(format!(
                    "{e} carries the label but HA does not discover it (blocked by the alexa filter or unsupported)"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_and_domains() {
        let d = domains(&["light.a".into(), "switch.b".into(), "light.c".into()]);
        assert_eq!(d, ["light", "switch"]);
        assert_eq!(
            yaml_snippet(&d),
            "alexa:\n  smart_home:\n    filter:\n      include_domains:\n        - light\n        - switch\n"
        );
    }

    #[test]
    fn labelled() {
        let labels = json!([{"label_id":"x","name":"Alexa Skill"}]);
        let ents = json!([
            {"entity_id":"light.b","labels":["x"]},
            {"entity_id":"light.a","labels":["x"]},
            {"entity_id":"light.n","labels":["y"]}
        ]);
        let reg = Registry::from_ha(&labels, &ents);
        assert_eq!(
            labelled_entities(&reg, "Alexa Skill"),
            ["light.a", "light.b"]
        );
        assert!(labelled_entities(&reg, "Nope").is_empty());
    }
}
