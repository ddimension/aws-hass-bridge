//! HA Alexa smart-home endpoint (`/api/alexa/smart_home`) over HTTP.

use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Why a call to HA failed. `code()` is the short error code of the protocol.
#[derive(Debug)]
pub enum HaError {
    Unreachable(String),
    Status(u16),
    /// HA answered a WebSocket command with an error result (`websocket` mode).
    Ws(String),
}

impl HaError {
    pub fn code(&self) -> String {
        match self {
            HaError::Unreachable(_) => "ha_unreachable".into(),
            HaError::Status(s) => format!("ha_http_{s}"),
            HaError::Ws(_) => "ha_ws_error".into(),
        }
    }
}

impl std::fmt::Display for HaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HaError::Unreachable(e) => write!(f, "HA unreachable: {e}"),
            HaError::Status(s) => write!(f, "HA returned HTTP {s}"),
            HaError::Ws(e) => write!(f, "HA WebSocket command failed: {e}"),
        }
    }
}

impl std::error::Error for HaError {}

pub struct HaHttp {
    client: reqwest::Client,
    endpoint: String,
    config_url: String,
}

impl HaHttp {
    pub fn new(base_url: &str, timeout: Duration) -> reqwest::Result<HaHttp> {
        Ok(HaHttp {
            client: reqwest::Client::builder().timeout(timeout).build()?,
            endpoint: format!("{}/api/alexa/smart_home", base_url.trim_end_matches('/')),
            config_url: format!("{}/api/config", base_url.trim_end_matches('/')),
        })
    }

    /// POSTs `{"directive": <directive>}` with the given HA token and returns HA's JSON answer.
    pub async fn post_directive(&self, token: &str, directive: &Value) -> Result<Value, HaError> {
        let unreachable = |e: reqwest::Error| HaError::Unreachable(e.without_url().to_string());
        let resp = self
            .client
            .post(&self.endpoint)
            .bearer_auth(token)
            .json(&json!({ "directive": directive }))
            .send()
            .await
            .map_err(unreachable)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(HaError::Status(status.as_u16()));
        }
        resp.json().await.map_err(unreachable)
    }

    /// HA core state from `GET /api/config` (`RUNNING` once startup is complete).
    pub async fn core_state(&self, token: &str) -> Result<String, HaError> {
        let unreachable = |e: reqwest::Error| HaError::Unreachable(e.without_url().to_string());
        let resp = self
            .client
            .get(&self.config_url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(unreachable)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(HaError::Status(status.as_u16()));
        }
        let v: Value = resp.json().await.map_err(unreachable)?;
        Ok(v.get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }
}

pub fn message_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("ahb-{ms:x}-{:x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}

fn header(namespace: &str, name: &str) -> Value {
    json!({"namespace": namespace, "name": name, "payloadVersion": "3", "messageId": message_id()})
}

fn scope() -> Value {
    json!({"type": "BearerToken", "token": "bridge"})
}

pub fn discover_directive() -> Value {
    json!({"header": header("Alexa.Discovery", "Discover"), "payload": {"scope": scope()}})
}

pub fn report_state_directive(endpoint_id: &str) -> Value {
    let mut header = header("Alexa", "ReportState");
    header["correlationToken"] = Value::String(message_id());
    json!({
        "header": header,
        "endpoint": {"endpointId": endpoint_id, "scope": scope(), "cookie": {}},
        "payload": {}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_shape() {
        let d = discover_directive();
        assert_eq!(d["header"]["namespace"], "Alexa.Discovery");
        assert_eq!(d["header"]["name"], "Discover");
        assert_eq!(d["payload"]["scope"]["token"], "bridge");
    }

    #[test]
    fn report_state_shape_and_unique_ids() {
        let a = report_state_directive("light#a");
        let b = report_state_directive("light#a");
        assert_eq!(a["header"]["name"], "ReportState");
        assert_eq!(a["endpoint"]["endpointId"], "light#a");
        assert_eq!(a["endpoint"]["scope"]["token"], "bridge");
        assert_ne!(a["header"]["messageId"], b["header"]["messageId"]);
        assert!(a["header"]["correlationToken"].is_string());
    }

    #[test]
    fn error_codes() {
        assert_eq!(HaError::Status(401).code(), "ha_http_401");
        assert_eq!(HaError::Unreachable("x".into()).code(), "ha_unreachable");
        assert_eq!(HaError::Ws("unknown_command".into()).code(), "ha_ws_error");
    }
}
