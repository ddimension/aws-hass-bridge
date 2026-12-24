//! Alexa Skill Management API over a small HTTP trait (faked in tests).

use crate::aws::Secret;
use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::time::Duration;

pub const BASE: &str = "https://api.amazonalexa.com";

pub struct Req {
    pub method: &'static str,
    pub url: String,
    /// May carry the access token: never print.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl fmt::Debug for Req {
    /// Method and URL without query (a presigned upload URL carries its signature there).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}",
            self.method,
            self.url.split('?').next().unwrap_or_default()
        )
    }
}

pub struct Resp {
    pub status: u16,
    /// Lowercase names
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// Human-readable messages of an error answer (never the request), at most `max` bytes.
    pub fn messages(&self, max: usize) -> String {
        let v = self.json();
        let mut out: Vec<String> = Vec::new();
        let mut add = |x: &Value| {
            if let Some(s) = x.as_str().filter(|s| !s.is_empty()) {
                out.push(s.to_string());
            }
        };
        add(&v["message"]);
        for key in ["violations", "errors"] {
            for e in v[key].as_array().into_iter().flatten() {
                add(&e["message"]);
            }
        }
        for r in v["skill"]["resources"].as_array().into_iter().flatten() {
            for e in r["errors"].as_array().into_iter().flatten() {
                add(&e["message"]);
            }
        }
        truncate(&out.join(" | "), max)
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// HTTP layer and sleeping; faked in tests.
pub trait Http: Send + Sync {
    fn send(&self, req: Req) -> impl Future<Output = Result<Resp, String>> + Send;
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + Send;
}

pub struct ReqwestHttp(reqwest::Client);

impl ReqwestHttp {
    pub fn new() -> Result<Self> {
        Ok(ReqwestHttp(
            reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()?,
        ))
    }
}

impl Http for ReqwestHttp {
    async fn send(&self, req: Req) -> Result<Resp, String> {
        let method =
            reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|e| e.to_string())?;
        let mut b = self.0.request(method, &req.url);
        for (k, v) in &req.headers {
            b = b.header(k, v);
        }
        let resp = b
            .body(req.body)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let body = resp
            .bytes()
            .await
            .map_err(|e| e.without_url().to_string())?;
        Ok(Resp {
            status,
            headers,
            body: body.to_vec(),
        })
    }

    async fn sleep(&self, d: Duration) {
        tokio::time::sleep(d).await
    }
}

const RETRIES: u32 = 4;
const RETRY_AFTER_MAX: u64 = 30;

/// Sends with retries on transport errors, 429 and 5xx (2, 4, 8, 16 s; `Retry-After` of a 429 wins,
/// capped at 30 s).
pub async fn send_retry<H: Http>(http: &H, make: impl Fn() -> Req) -> Result<Resp> {
    send_with(http, make, true).await
}

/// `retry_ambiguous = false` is for calls that are not idempotent: a transport error or 5xx may
/// mean the call was executed, so only 429 ("not done") is retried.
pub async fn send_with<H: Http>(
    http: &H,
    make: impl Fn() -> Req,
    retry_ambiguous: bool,
) -> Result<Resp> {
    let mut attempt = 0;
    loop {
        let r = http.send(make()).await;
        let (throttled, ambiguous) = match &r {
            Ok(resp) => (resp.status == 429, resp.status >= 500),
            Err(_) => (false, true),
        };
        let retry = throttled || (ambiguous && retry_ambiguous);
        if !retry || attempt >= RETRIES {
            return r.map_err(|e| anyhow!("request failed: {e}"));
        }
        attempt += 1;
        let after = match &r {
            Ok(resp) if throttled => resp
                .header("retry-after")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|s| s.min(RETRY_AFTER_MAX)),
            _ => None,
        };
        http.sleep(Duration::from_secs(after.unwrap_or(1 << attempt)))
            .await;
    }
}

/// SMAPI client with an access token.
pub struct Smapi<'a, H> {
    pub http: &'a H,
    token: Secret,
}

impl<'a, H: Http> Smapi<'a, H> {
    pub fn new(http: &'a H, token: Secret) -> Self {
        Smapi { http, token }
    }

    /// `path` is an API path or an absolute URL (import status links).
    pub async fn call(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Resp> {
        self.call_with(method, path, body, true).await
    }

    /// For non-idempotent calls: no retry after a transport error or 5xx (429 is still retried).
    pub async fn call_once(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Resp> {
        self.call_with(method, path, body, false).await
    }

    async fn call_with(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        retry_ambiguous: bool,
    ) -> Result<Resp> {
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{BASE}{path}")
        };
        let bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
        send_with(
            self.http,
            || Req {
                method,
                url: url.clone(),
                headers: vec![
                    // the raw access token, as the ASK CLI and scripts/smapi.sh send it
                    ("authorization".into(), self.token.expose().into()),
                    ("content-type".into(), "application/json".into()),
                ],
                body: bytes.clone(),
            },
            retry_ambiguous,
        )
        .await
    }

    /// Like `call`, but any status outside `ok` is an error with the API's messages.
    pub async fn expect(
        &self,
        what: &str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        ok: &[u16],
    ) -> Result<Resp> {
        let r = self.call(method, path, body).await?;
        if !ok.contains(&r.status) {
            let m = r.messages(400);
            if m.is_empty() {
                bail!("{what}: unexpected HTTP {}", r.status);
            }
            bail!("{what}: unexpected HTTP {}: {m}", r.status);
        }
        Ok(r)
    }
}

impl<H: Http> Smapi<'_, H> {
    /// Non-idempotent call: a transport error or 5xx leaves the outcome open and is reported so.
    pub async fn expect_once(
        &self,
        what: &str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        ok: &[u16],
    ) -> Result<Resp> {
        let r = self
            .call_once(method, path, body)
            .await
            .map_err(|e| unknown_outcome(what, &e.to_string()))?;
        if r.status >= 500 {
            return Err(unknown_outcome(what, &format!("HTTP {}", r.status)));
        }
        if !ok.contains(&r.status) {
            let m = r.messages(400);
            if m.is_empty() {
                bail!("{what}: unexpected HTTP {}", r.status);
            }
            bail!("{what}: unexpected HTTP {}: {m}", r.status);
        }
        Ok(r)
    }
}

fn unknown_outcome(what: &str, detail: &str) -> anyhow::Error {
    anyhow!(
        "{what}: {detail}; it was not retried and may have been done, check the developer console"
    )
}
