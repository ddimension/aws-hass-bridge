//! Configuration, secrets, the abstractions over AWS / HTTP and the shared context.

use crate::Error;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

pub const PROFILE_URL: &str = "https://api.amazon.com/user/profile";
pub const LWA_TOKEN_URL: &str = "https://api.amazon.com/auth/o2/token";

#[derive(Debug, Clone)]
pub struct Config {
    pub thing: String,
    pub table: String,
    pub iot_endpoint: String,
    pub event_gateway_url: String,
    pub ssm_prefix: String,
    pub heartbeat_max_age_s: u64,
    pub response_timeout_ms: u64,
    /// Auto-approve unknown Amazon accounts as `acct-…` callers (docs/linking.md).
    pub auto_approve_linking: bool,
}

impl Config {
    pub fn from_env() -> Result<Self, Error> {
        let req = |k: &str| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| Error::new(format!("environment variable {k} is not set")))
        };
        let num = |k: &str, default: u64| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let thing = req("THING")?;
        ahb_protocol::validate_thing(&thing).map_err(|e| Error::new(e.to_string()))?;
        Ok(Config {
            ssm_prefix: std::env::var("SSM_PREFIX").unwrap_or_else(|_| format!("/ahb/{thing}/")),
            table: req("TABLE")?,
            iot_endpoint: req("IOT_DATA_ENDPOINT")?,
            event_gateway_url: std::env::var("EVENT_GATEWAY_URL")
                .unwrap_or_else(|_| "https://api.eu.amazonalexa.com/v3/events".into()),
            heartbeat_max_age_s: num("HEARTBEAT_MAX_AGE", 180),
            response_timeout_ms: num("RESPONSE_TIMEOUT_MS", 4000),
            auto_approve_linking: std::env::var("AUTO_APPROVE_LINKING").is_ok_and(|v| v == "true"),
            thing,
        })
    }
}

/// SSM configuration, read once per cold start.
#[derive(Debug, Clone)]
pub struct Secrets {
    /// Alexa Skill Messaging client of the skill (SMAPI `/v1/skills/{id}/credentials`), used to redeem
    /// AcceptGrant codes and refresh the event gateway tokens. Not the LWA security profile.
    pub client_id: String,
    pub client_secret: String,
    /// Amazon `user_id` to caller name.
    pub callers: HashMap<String, String>,
}

/// AWS calls the Lambda needs. Items are plain JSON objects (see `attr`).
#[allow(async_fn_in_trait)]
pub trait Aws {
    /// Eventually consistent GetItem.
    async fn get_item(&self, pk: &str) -> Result<Option<Value>, Error>;
    /// Eventually consistent BatchGetItem; returns the items found, by `pk`.
    async fn batch_get(&self, pks: &[String]) -> Result<HashMap<String, Value>, Error>;
    /// PutItem with `ReturnValues: ALL_OLD`; returns the previous item.
    async fn put_item(&self, item: &Value) -> Result<Option<Value>, Error>;
    /// UpdateItem `SET` of the given top-level attributes.
    async fn update_item(&self, pk: &str, set: &Map<String, Value>) -> Result<(), Error>;
    /// IoT Data publish, QoS 1.
    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), Error>;
    /// SSM GetParameters with decryption; returns name to value.
    async fn ssm_get(&self, names: &[String]) -> Result<HashMap<String, String>, Error>;
}

pub struct WebResponse {
    pub status: u16,
    /// Parsed JSON body, `Null` if there is none or it is not JSON.
    pub body: Value,
}

/// Outbound HTTPS to Amazon (LWA, profile, Alexa event gateway).
#[allow(async_fn_in_trait)]
pub trait Web {
    async fn get_bearer(&self, url: &str, token: &str) -> Result<WebResponse, Error>;
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<WebResponse, Error>;
    /// POST JSON with `Authorization: Bearer <bearer>` (the Alexa event gateway requires it for
    /// Discovery reports, in addition to the token in the payload).
    async fn post_json(&self, url: &str, bearer: &str, body: &Value) -> Result<WebResponse, Error>;
}

pub struct Ctx<A, W> {
    pub cfg: Config,
    pub aws: A,
    pub web: W,
    secrets: OnceCell<Secrets>,
    /// Last read `disc` item with its version (`discv`), reused while the version matches.
    disc_memo: Mutex<Option<(String, Arc<Value>)>>,
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
}

pub const DISC_PK: &str = "disc";
/// Small item `{pk: "discv", ver}` written next to `disc`.
pub const DISC_VERSION_PK: &str = "discv";
pub const DISC_VERSION_FIELD: &str = "ver";

impl<A: Aws, W: Web> Ctx<A, W> {
    pub fn new(cfg: Config, aws: A, web: W, clock: Box<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Ctx {
            cfg,
            aws,
            web,
            secrets: OnceCell::new(),
            disc_memo: Mutex::new(None),
            clock,
        }
    }

    /// Wall clock in milliseconds since the unix epoch.
    pub fn now_ms(&self) -> u64 {
        (self.clock)()
    }

    pub fn now_s(&self) -> u64 {
        self.now_ms() / 1000
    }

    /// The discovery item (about 130 KB, 10 read units). Reused from memory while the small `discv`
    /// item (0.5 read units, read with the other keys) names the same version; else read again.
    pub async fn disc(&self, version: Option<&str>) -> Result<Option<Arc<Value>>, Error> {
        if let (Some(v), Some((mv, d))) = (version, self.disc_memo.lock().unwrap().as_ref())
            && mv == v
        {
            return Ok(Some(d.clone()));
        }
        let Some(item) = self.aws.get_item(DISC_PK).await? else {
            return Ok(None);
        };
        let item = Arc::new(item);
        if let Some(v) = item[DISC_VERSION_FIELD].as_str() {
            *self.disc_memo.lock().unwrap() = Some((v.to_string(), item.clone()));
        }
        Ok(Some(item))
    }

    /// SSM parameters, loaded on first use and then kept for the life of the instance.
    pub async fn secrets(&self) -> Result<&Secrets, Error> {
        self.secrets
            .get_or_try_init(|| async {
                let p = &self.cfg.ssm_prefix;
                let names = ["event_client_id", "event_client_secret", "callers"]
                    .map(|n| format!("{p}{n}"));
                let got = self.aws.ssm_get(&names).await?;
                let get = |n: &str| {
                    got.get(&format!("{p}{n}"))
                        .cloned()
                        .ok_or_else(|| Error::new(format!("SSM parameter {n} missing")))
                };
                let callers: HashMap<String, String> = serde_json::from_str(&get("callers")?)
                    .map_err(|_| Error::new("SSM parameter callers is not a JSON object"))?;
                Ok(Secrets {
                    client_id: get("event_client_id")?,
                    client_secret: get("event_client_secret")?,
                    callers,
                })
            })
            .await
    }
}

/// Pseudo-random UUID-shaped message id (not security relevant).
pub fn new_message_id(seed: u64) -> String {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let h = hex::encode(Sha256::digest(format!("{seed}/{n}/{nanos}")));
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}
