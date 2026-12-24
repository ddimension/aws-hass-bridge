//! Signed AWS requests over a pluggable transport: JSON 1.0/1.1 APIs (DynamoDB, SSM, CloudWatch Logs),
//! REST-JSON APIs (IoT control plane, Lambda) and the form-encoded query APIs (IAM, STS).

use super::sigv4::{self, Scope};
use super::{Credentials, Secret};
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::time::Duration;

pub struct HttpRequest {
    pub method: &'static str,
    pub url: String,
    /// Includes `authorization` (and the security token): never print them.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.method, self.url)
    }
}

pub struct HttpResponse {
    pub status: u16,
    /// Lowercase names
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// HTTP layer, clock and sleeping; faked in tests.
pub trait Transport: Send + Sync {
    fn send(&self, req: HttpRequest) -> impl Future<Output = Result<HttpResponse, String>> + Send;
    fn now_secs(&self) -> u64;
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> + Send;
}

/// Error response of an AWS API (or a transport failure with status 0).
#[derive(Debug, Clone)]
pub struct AwsError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl fmt::Display for AwsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (HTTP {}): {}", self.code, self.status, self.message)
    }
}

impl std::error::Error for AwsError {}

impl AwsError {
    pub fn is_not_found(&self) -> bool {
        self.status == 404 || self.code.contains("NotFound") || self.code == "NoSuchEntity"
    }

    pub fn is_exists(&self) -> bool {
        // Lambda reports transient "update in progress" conflicts with the same code
        if self.code == "ResourceConflictException" {
            return self.message.to_lowercase().contains("already exist");
        }
        matches!(
            self.code.as_str(),
            "ResourceAlreadyExistsException"
                | "ResourceInUseException"
                | "EntityAlreadyExists"
                | "AlreadyExistsException"
                | "ParameterAlreadyExists"
        )
    }

    fn is_throttle(&self) -> bool {
        self.status == 429
            || self.status >= 500
            || self.code.contains("Throttl")
            || self.code == "TooManyRequestsException"
            || (self.code == "ResourceConflictException" && !self.is_exists())
    }

    /// A freshly created access key is not accepted everywhere right away.
    fn is_key_not_ready(&self) -> bool {
        matches!(
            self.code.as_str(),
            "UnrecognizedClientException"
                | "InvalidClientTokenId"
                | "AccessDenied"
                | "AccessDeniedException"
        )
    }

    /// IAM changes are eventually consistent: a fresh role cannot be assumed for a few seconds.
    fn is_propagation(&self) -> bool {
        let m = self.message.to_lowercase();
        (self.status == 400 || self.status == 403)
            && (m.contains("cannot be assumed") || m.contains("unable to assume"))
    }
}

/// Tolerates "already exists": `Ok(None)` instead of the error.
pub fn or_exists<T>(r: Result<T, AwsError>) -> Result<Option<T>, AwsError> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.is_exists() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Tolerates "not found" (teardown).
pub fn or_missing<T>(r: Result<T, AwsError>) -> Result<Option<T>, AwsError> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.is_not_found() => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Copy)]
pub enum QueryApi {
    Iam,
    Sts,
}

/// A REST-JSON service: host prefix, signing name, and whether 5xx answers are retried
/// (not for calls that may have created something, e.g. CreateCertificateFromCsr).
#[derive(Clone, Copy)]
pub struct Svc {
    pub host: &'static str,
    pub sign: &'static str,
    pub retry_5xx: bool,
}

/// IoT control plane (signing name `iot`, as in botocore).
pub const IOT: Svc = Svc {
    host: "iot",
    sign: "iot",
    retry_5xx: true,
};
pub const LAMBDA: Svc = Svc {
    host: "lambda",
    sign: "lambda",
    retry_5xx: true,
};

impl Svc {
    pub fn once(self) -> Svc {
        Svc {
            retry_5xx: false,
            ..self
        }
    }
}

struct Call {
    retry_5xx: bool,
    host: String,
    sign_region: String,
    sign_service: String,
    method: &'static str,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

pub struct Client<T> {
    transport: T,
    creds: Credentials,
    pub region: String,
    /// Pause between retries (throttling, IAM propagation)
    pub retry_delay: Duration,
    /// Retry "invalid key" answers for ~30 s (use right after the key was created)
    pub retry_auth: bool,
}

impl<T: Transport> Client<T> {
    pub fn new(transport: T, creds: Credentials, region: &str) -> Self {
        Client {
            transport,
            creds,
            region: region.into(),
            retry_delay: Duration::from_secs(4),
            retry_auth: false,
        }
    }

    pub async fn sleep(&self, d: Duration) {
        self.transport.sleep(d).await
    }

    /// JSON 1.0/1.1 API (`X-Amz-Target`). `service` is both host prefix and signing name.
    pub async fn json(
        &self,
        service: &str,
        version: &str,
        target: &str,
        body: &Value,
    ) -> Result<Value, AwsError> {
        let call = Call {
            retry_5xx: true,
            host: format!("{service}.{}.amazonaws.com", self.region),
            sign_region: self.region.clone(),
            sign_service: service.into(),
            method: "POST",
            path: "/".into(),
            query: String::new(),
            headers: vec![
                (
                    "content-type".into(),
                    format!("application/x-amz-json-{version}"),
                ),
                ("x-amz-target".into(), target.into()),
            ],
            body: body.to_string().into_bytes(),
        };
        parse_json(&self.execute(&call).await?)
    }

    /// REST-JSON API of service `(host prefix, signing name)`. `path` is already percent-encoded; `query` pairs are encoded here.
    /// The IoT control plane signs as `execute-api`, Lambda as `lambda`.
    pub async fn rest(
        &self,
        svc: Svc,
        method: &'static str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value, AwsError> {
        let mut h: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if body.is_some() {
            h.push(("content-type".into(), "application/json".into()));
        }
        let call = Call {
            retry_5xx: svc.retry_5xx,
            host: format!("{}.{}.amazonaws.com", svc.host, self.region),
            sign_region: self.region.clone(),
            sign_service: svc.sign.into(),
            method,
            path: path.into(),
            query: canonical_query(query),
            headers: h,
            body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
        };
        parse_json(&self.execute(&call).await?)
    }

    /// IAM/STS query API (form-encoded POST, XML response). Returns the XML.
    pub async fn query(
        &self,
        api: QueryApi,
        action: &str,
        params: &[(&str, &str)],
    ) -> Result<String, AwsError> {
        // IAM is global (signed for us-east-1); STS uses the regional endpoint.
        let (host, sign_region, service, version) = match api {
            QueryApi::Iam => (
                "iam.amazonaws.com".to_string(),
                "us-east-1".to_string(),
                "iam",
                "2010-05-08",
            ),
            QueryApi::Sts => (
                format!("sts.{}.amazonaws.com", self.region),
                self.region.clone(),
                "sts",
                "2011-06-15",
            ),
        };
        let mut form = format!("Action={action}&Version={version}");
        for (k, v) in params {
            form.push_str(&format!("&{k}={}", sigv4::uri_encode(v, false)));
        }
        let call = Call {
            retry_5xx: true,
            host,
            sign_region,
            sign_service: service.into(),
            method: "POST",
            path: "/".into(),
            query: String::new(),
            headers: vec![(
                "content-type".into(),
                "application/x-www-form-urlencoded; charset=utf-8".into(),
            )],
            body: form.into_bytes(),
        };
        let resp = self.execute(&call).await?;
        Ok(String::from_utf8_lossy(&resp.body).into_owned())
    }

    async fn execute(&self, call: &Call) -> Result<HttpResponse, AwsError> {
        let mut attempts = 0;
        loop {
            let resp = self
                .transport
                .send(self.sign(call))
                .await
                .map_err(|m| AwsError {
                    status: 0,
                    code: "TransportError".into(),
                    message: m,
                })?;
            if (200..300).contains(&resp.status) {
                return Ok(resp);
            }
            let err = parse_error(&resp);
            attempts += 1;
            let server_error_ok = call.retry_5xx || err.status < 500;
            let retry = (err.is_throttle() && server_error_ok && attempts <= 5)
                || (err.is_propagation() && attempts <= 15)
                || (self.retry_auth && err.is_key_not_ready() && attempts <= 8);
            if !retry {
                return Err(err);
            }
            self.transport.sleep(self.retry_delay).await;
        }
    }

    fn sign(&self, call: &Call) -> HttpRequest {
        let amz_date = sigv4::amz_date(self.transport.now_secs());
        let mut headers = vec![
            ("host".to_string(), call.host.clone()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(t) = &self.creds.session_token {
            headers.push(("x-amz-security-token".into(), t.expose().into()));
        }
        headers.extend(call.headers.iter().cloned());
        let auth = sigv4::authorization(
            &sigv4::Credentials {
                access_key: self.creds.access_key_id.clone(),
                secret_key: self.creds.secret_access_key.expose().into(),
                session_token: None,
            },
            &Scope {
                region: &call.sign_region,
                service: &call.sign_service,
            },
            &amz_date,
            call.method,
            &call.path,
            &call.query,
            &headers,
            &call.body,
        );
        headers.retain(|(k, _)| k != "host");
        headers.push(("authorization".into(), auth));
        let mut url = format!("https://{}{}", call.host, call.path);
        if !call.query.is_empty() {
            url.push('?');
            url.push_str(&call.query);
        }
        HttpRequest {
            method: call.method,
            url,
            headers,
            body: call.body.clone(),
        }
    }
}

/// Sorted, percent-encoded query string.
fn canonical_query(pairs: &[(&str, &str)]) -> String {
    let mut p: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (sigv4::uri_encode(k, false), sigv4::uri_encode(v, false)))
        .collect();
    p.sort();
    p.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_json(resp: &HttpResponse) -> Result<Value, AwsError> {
    if resp.body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&resp.body).map_err(|e| AwsError {
        status: resp.status,
        code: "InvalidResponse".into(),
        message: format!("response is not JSON: {e}"),
    })
}

fn parse_error(resp: &HttpResponse) -> AwsError {
    let header = resp
        .headers
        .iter()
        .find(|(k, _)| k == "x-amzn-errortype")
        .map(|(_, v)| v.clone());
    let text = String::from_utf8_lossy(&resp.body);
    let (mut code, message) = if text.trim_start().starts_with('<') {
        (
            xml_text(&text, "Code").unwrap_or_default(),
            xml_text(&text, "Message").unwrap_or_default(),
        )
    } else {
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let pick = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| v[*k].as_str())
                .unwrap_or_default()
                .to_string()
        };
        (
            pick(&["__type", "code", "Type"]),
            pick(&["message", "Message"]),
        )
    };
    if let Some(h) = header {
        code = h;
    }
    // "com.amazon...#Code" and "Code:http://..." forms
    let code = code.split(':').next().unwrap_or_default();
    let code = code.rsplit('#').next().unwrap_or_default();
    AwsError {
        status: resp.status,
        code: if code.is_empty() {
            "Unknown".into()
        } else {
            code.into()
        },
        message,
    }
}

/// Text of the first `<tag>` element (no attributes expected), with XML entities decoded.
pub fn xml_text(xml: &str, tag: &str) -> Option<String> {
    xml_all(xml, tag).into_iter().next()
}

pub fn xml_all(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(s) = rest.find(&open) {
        let after = &rest[s + open.len()..];
        let Some(e) = after.find(&close) else { break };
        out.push(
            after[..e]
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&"),
        );
        rest = &after[e + close.len()..];
    }
    out
}

impl Credentials {
    pub fn new(id: &str, secret: &str, token: Option<&str>) -> Self {
        Credentials {
            access_key_id: id.into(),
            secret_access_key: Secret::new(secret),
            session_token: token.map(Secret::new),
        }
    }

    /// From `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN`.
    pub fn from_env() -> anyhow::Result<Self> {
        let var = |k: &str| {
            std::env::var(k).map_err(|_| anyhow::anyhow!("environment variable {k} is not set"))
        };
        Ok(Credentials::new(
            &var("AWS_ACCESS_KEY_ID")?,
            &var("AWS_SECRET_ACCESS_KEY")?,
            std::env::var("AWS_SESSION_TOKEN").ok().as_deref(),
        ))
    }
}

/// reqwest (rustls) transport for real calls.
pub struct HttpTransport(pub reqwest::Client);

impl HttpTransport {
    pub fn new() -> anyhow::Result<Self> {
        Ok(HttpTransport(
            reqwest::Client::builder()
                .timeout(Duration::from_secs(90))
                .build()?,
        ))
    }
}

impl Transport for HttpTransport {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, String> {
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
        Ok(HttpResponse {
            status,
            headers,
            body: body.to_vec(),
        })
    }

    fn now_secs(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    async fn sleep(&self, d: Duration) {
        tokio::time::sleep(d).await
    }
}
