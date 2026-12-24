//! In-memory fakes for tests.

use crate::Error;
use crate::attr::{from_attr, to_attr};
use crate::env::{Aws, Config, Ctx, Web, WebResponse};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const NOW_MS: u64 = 1_765_300_000_000;

#[derive(Default)]
pub struct FakeAws {
    pub items: Mutex<HashMap<String, Value>>,
    pub published: Mutex<Vec<(String, Value)>>,
    pub updates: Mutex<Vec<(String, Map<String, Value>)>>,
    pub ssm: Mutex<HashMap<String, String>>,
    pub ssm_calls: AtomicU64,
    /// After a publish: (item to appear, number of `resp#` GetItems that still miss).
    pub reply: Mutex<Option<(Value, u32)>>,
    pub fail_publish: Mutex<bool>,
}

impl FakeAws {
    pub fn put(&self, item: Value) {
        let pk = item["pk"].as_str().unwrap().to_string();
        self.items.lock().unwrap().insert(pk, item);
    }
    pub fn get(&self, pk: &str) -> Option<Value> {
        self.items.lock().unwrap().get(pk).cloned()
    }
}

impl Aws for FakeAws {
    async fn get_item(&self, pk: &str) -> Result<Option<Value>, Error> {
        if pk.starts_with("resp#") {
            let mut r = self.reply.lock().unwrap();
            if let Some((item, misses)) = r.as_mut() {
                if *misses == 0 && item["pk"] == pk {
                    return Ok(Some(item.clone()));
                }
                *misses = misses.saturating_sub(1);
            }
            return Ok(None);
        }
        Ok(self.get(pk))
    }

    async fn batch_get(&self, pks: &[String]) -> Result<HashMap<String, Value>, Error> {
        Ok(pks
            .iter()
            .filter_map(|p| self.get(p).map(|i| (p.clone(), i)))
            .collect())
    }

    async fn put_item(&self, item: &Value) -> Result<Option<Value>, Error> {
        // exercise the attribute converter like the real client does
        let item = from_attr(&to_attr(item))?;
        let pk = item["pk"].as_str().unwrap().to_string();
        Ok(self.items.lock().unwrap().insert(pk, item))
    }

    async fn update_item(&self, pk: &str, set: &Map<String, Value>) -> Result<(), Error> {
        self.updates.lock().unwrap().push((pk.into(), set.clone()));
        let mut items = self.items.lock().unwrap();
        let e = items.entry(pk.into()).or_insert_with(|| json!({"pk": pk}));
        for (k, v) in set {
            e[k] = v.clone();
        }
        Ok(())
    }

    async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), Error> {
        if *self.fail_publish.lock().unwrap() {
            return Err(Error::new("publish failed"));
        }
        let v: Value = serde_json::from_slice(&payload).unwrap();
        self.published.lock().unwrap().push((topic.into(), v));
        Ok(())
    }

    async fn ssm_get(&self, names: &[String]) -> Result<HashMap<String, String>, Error> {
        self.ssm_calls.fetch_add(1, Ordering::SeqCst);
        let ssm = self.ssm.lock().unwrap();
        Ok(names
            .iter()
            .filter_map(|n| ssm.get(n).map(|v| (n.clone(), v.clone())))
            .collect())
    }
}

type Call = (String, String, Value, Option<String>);

#[derive(Default)]
pub struct FakeWeb {
    /// Canned answers by URL prefix, consumed from the front per URL.
    pub answers: Mutex<HashMap<String, Vec<(u16, Value)>>>,
    /// Recorded requests: (method, url, body or form as JSON, bearer token).
    pub calls: Mutex<Vec<Call>>,
}

impl FakeWeb {
    pub fn answer(&self, url: &str, status: u16, body: Value) {
        self.answers
            .lock()
            .unwrap()
            .entry(url.into())
            .or_default()
            .push((status, body));
    }
    pub fn calls_to(&self, url: &str) -> Vec<(String, Value, Option<String>)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.1 == url)
            .map(|c| (c.0.clone(), c.2.clone(), c.3.clone()))
            .collect()
    }
    fn next(&self, method: &str, url: &str, body: Value, bearer: Option<&str>) -> WebResponse {
        self.calls.lock().unwrap().push((
            method.into(),
            url.into(),
            body,
            bearer.map(String::from),
        ));
        let mut a = self.answers.lock().unwrap();
        let (status, body) = match a.get_mut(url) {
            Some(l) if l.len() > 1 => l.remove(0),
            Some(l) if l.len() == 1 => l[0].clone(),
            _ => (404, Value::Null),
        };
        WebResponse { status, body }
    }
}

impl Web for FakeWeb {
    async fn get_bearer(&self, url: &str, token: &str) -> Result<WebResponse, Error> {
        Ok(self.next("GET", url, Value::Null, Some(token)))
    }
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<WebResponse, Error> {
        let m: Map<String, Value> = form
            .iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect();
        Ok(self.next("POST", url, Value::Object(m), None))
    }
    async fn post_json(
        &self,
        url: &str,
        _bearer: &str,
        body: &Value,
    ) -> Result<WebResponse, Error> {
        Ok(self.next("POST", url, body.clone(), None))
    }
}

pub type TestCtx = Ctx<FakeAws, FakeWeb>;

pub struct Harness {
    pub ctx: TestCtx,
    pub clock: Arc<AtomicU64>,
}

pub const GATEWAY: &str = "https://gw.test/v3/events";

pub fn harness() -> Harness {
    let clock = Arc::new(AtomicU64::new(NOW_MS));
    let c = clock.clone();
    let cfg = Config {
        thing: "home".into(),
        table: "ahb-home".into(),
        iot_endpoint: "iot.test".into(),
        event_gateway_url: GATEWAY.into(),
        ssm_prefix: "/ahb/home/".into(),
        heartbeat_max_age_s: 180,
        response_timeout_ms: 4000,
        auto_approve_linking: false,
    };
    let aws = FakeAws::default();
    {
        let mut s = aws.ssm.lock().unwrap();
        s.insert("/ahb/home/event_client_id".into(), "cid".into());
        s.insert("/ahb/home/event_client_secret".into(), "csecret".into());
        s.insert(
            "/ahb/home/callers".into(),
            r#"{"amzn1.account.A":"alice","amzn1.account.B":"bob"}"#.into(),
        );
    }
    let ctx = Ctx::new(
        cfg,
        aws,
        FakeWeb::default(),
        Box::new(move || c.load(Ordering::SeqCst)),
    );
    Harness { ctx, clock }
}

/// Heartbeat, discovery (light#a: alice+bob, switch#b: alice) and token cache for "tok1".
pub fn seed(h: &Harness) {
    let a = &h.ctx.aws;
    a.put(json!({"pk":"hb","v":1,"type":"heartbeat","thing":"home","ts":NOW_MS-1000,"version":"0.1.0"}));
    a.put(json!({"pk":"disc","v":1,"type":"discovery","thing":"home","ts":NOW_MS,"hash":"h",
        "endpoints":[{"endpointId":"light#a","friendlyName":"A"},{"endpointId":"switch#b","friendlyName":"B"}],
        "visibility":{"light#a":["alice","bob"],"switch#b":["alice"]},"ver":"v1"}));
    a.put(json!({"pk":"discv","ver":"v1"}));
    a.put(json!({"pk": format!("tok#{}", sha("tok1")), "caller":"alice","ttl":NOW_MS/1000+100}));
}

pub fn sha(s: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(s.as_bytes()))
}
