//! Wire protocol v1 of aws-hass-bridge (see `docs/protocol.md`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Protocol major version carried in every message as `v`.
pub const VERSION: u32 = 1;
/// Maximum size of one IoT message payload.
pub const MAX_MESSAGE_BYTES: usize = 128 * 1024;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid thing name: {0}")]
    InvalidThing(String),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(String),
    #[error("message too large: {0} bytes (max {MAX_MESSAGE_BYTES})")]
    TooLarge(usize),
    #[error("invalid message: {0}")]
    Json(String),
}

/// Message kinds that the bridge sends via Basic Ingest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Resp,
    State,
    Disc,
    Hb,
}

impl Kind {
    fn suffix(self) -> &'static str {
        match self {
            Kind::Resp => "resp",
            Kind::State => "state",
            Kind::Disc => "disc",
            Kind::Hb => "hb",
        }
    }
}

/// Validates a thing name: `[a-z0-9-]+`, 1..=64 characters.
pub fn validate_thing(thing: &str) -> Result<(), Error> {
    let ok = (1..=64).contains(&thing.len())
        && thing
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidThing(thing.to_string()))
    }
}

/// `ahb/{thing}/req/{id}`
pub fn req_topic(thing: &str, id: &str) -> String {
    format!("ahb/{thing}/req/{id}")
}

/// `ahb/{thing}/req/+`
pub fn req_filter(thing: &str) -> String {
    format!("ahb/{thing}/req/+")
}

/// Thing name with `-` replaced by `_` (IoT rule names).
pub fn rule_thing(thing: &str) -> String {
    thing.replace('-', "_")
}

/// `$aws/rules/ahb_{rule_thing}_{kind}`
pub fn ingest_topic(thing: &str, kind: Kind) -> String {
    format!("$aws/rules/ahb_{}_{}", rule_thing(thing), kind.suffix())
}

/// Alexa endpoint id (`light#kueche`) to HA entity id (`light.kueche`).
pub fn endpoint_to_entity(endpoint_id: &str) -> String {
    endpoint_id.replacen('#', ".", 1)
}

/// HA entity id (`light.kueche`) to Alexa endpoint id (`light#kueche`).
pub fn entity_to_endpoint(entity_id: &str) -> String {
    entity_id.replacen('.', "#", 1)
}

/// SHA-256 (hex) of the compact JSON serialisation of the slice.
///
/// Deterministic for equal `Value`s: serde_json's default map type is ordered
/// (sorted by key), so the same endpoints always yield the same hash. Without
/// the `preserve_order` feature, key order of the input does not matter.
pub fn discovery_hash(endpoints: &[Value]) -> String {
    let bytes = serde_json::to_vec(endpoints).expect("Value serialises");
    hex::encode(Sha256::digest(bytes))
}

/// Replaces tokens/codes in an Alexa directive with `"bridge"`. Missing paths are ignored.
pub fn redact_directive(mut v: Value) -> Value {
    const PATHS: [&str; 4] = [
        "/directive/endpoint/scope/token",
        "/directive/payload/scope/token",
        "/directive/payload/grantee/token",
        "/directive/payload/grant/code",
    ];
    for path in PATHS {
        if let Some(slot) = v.pointer_mut(path) {
            *slot = Value::String("bridge".into());
        }
    }
    v
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    pub id: String,
    pub caller: String,
    pub ts: u64,
    pub directive: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub v: u32,
    pub thing: String,
    pub id: String,
    pub ok: bool,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub v: u32,
    pub thing: String,
    pub endpoint_id: String,
    pub ts: u64,
    pub report: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Discovery {
    pub v: u32,
    pub thing: String,
    pub ts: u64,
    pub hash: String,
    pub endpoints: Vec<Value>,
    pub visibility: BTreeMap<String, Vec<String>>,
    /// Forced re-announce (HA button): the Lambda stores the discovery even if unchanged and sends
    /// an AddOrUpdateReport with every visible endpoint to every linked caller.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reannounce: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub v: u32,
    pub thing: String,
    pub ts: u64,
    pub version: String,
}

/// Auto-approved Amazon account (Lambda to bridge), see `docs/linking.md`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub v: u32,
    pub caller: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub ts: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Message {
    Request(Request),
    Response(Response),
    State(State),
    Discovery(Discovery),
    Heartbeat(Heartbeat),
    Account(Account),
}

impl Message {
    pub fn request(id: &str, caller: &str, ts: u64, directive: Value) -> Self {
        Message::Request(Request {
            v: VERSION,
            id: id.into(),
            caller: caller.into(),
            ts,
            directive,
        })
    }

    pub fn response_ok(thing: &str, id: &str, ms: u64, response: Value) -> Self {
        Message::Response(Response {
            v: VERSION,
            thing: thing.into(),
            id: id.into(),
            ok: true,
            ms,
            response: Some(response),
            error: None,
        })
    }

    pub fn response_err(thing: &str, id: &str, ms: u64, error: &str) -> Self {
        Message::Response(Response {
            v: VERSION,
            thing: thing.into(),
            id: id.into(),
            ok: false,
            ms,
            response: None,
            error: Some(error.into()),
        })
    }

    pub fn state(thing: &str, endpoint_id: &str, ts: u64, report: Value) -> Self {
        Message::State(State {
            v: VERSION,
            thing: thing.into(),
            endpoint_id: endpoint_id.into(),
            ts,
            report,
        })
    }

    pub fn discovery(
        thing: &str,
        ts: u64,
        endpoints: Vec<Value>,
        visibility: BTreeMap<String, Vec<String>>,
    ) -> Self {
        Message::Discovery(Discovery {
            v: VERSION,
            thing: thing.into(),
            ts,
            hash: discovery_hash(&endpoints),
            endpoints,
            visibility,
            reannounce: false,
        })
    }

    /// Like `discovery`, but asks the Lambda to re-announce every endpoint even if unchanged.
    pub fn discovery_reannounce(
        thing: &str,
        ts: u64,
        endpoints: Vec<Value>,
        visibility: BTreeMap<String, Vec<String>>,
    ) -> Self {
        match Self::discovery(thing, ts, endpoints, visibility) {
            Message::Discovery(d) => Message::Discovery(Discovery {
                reannounce: true,
                ..d
            }),
            m => m,
        }
    }

    pub fn heartbeat(thing: &str, ts: u64, version: &str) -> Self {
        Message::Heartbeat(Heartbeat {
            v: VERSION,
            thing: thing.into(),
            ts,
            version: version.into(),
        })
    }

    pub fn account(caller: &str, name: Option<&str>, email: Option<&str>, ts: u64) -> Self {
        Message::Account(Account {
            v: VERSION,
            caller: caller.into(),
            name: name.map(Into::into),
            email: email.map(Into::into),
            ts,
        })
    }

    /// Parses a message; checks size first, then `v`, then the full structure.
    pub fn parse(bytes: &[u8]) -> Result<Message, Error> {
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(Error::TooLarge(bytes.len()));
        }
        let raw: Value = serde_json::from_slice(bytes).map_err(|e| Error::Json(e.to_string()))?;
        match raw.get("v") {
            Some(v) if v.as_u64() == Some(VERSION as u64) => {}
            Some(v) => return Err(Error::UnsupportedVersion(v.to_string())),
            None => return Err(Error::UnsupportedVersion("missing".into())),
        }
        serde_json::from_value(raw).map_err(|e| Error::Json(e.to_string()))
    }

    /// Serialises to JSON, enforcing [`MAX_MESSAGE_BYTES`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let b = serde_json::to_vec(self).map_err(|e| Error::Json(e.to_string()))?;
        if b.len() > MAX_MESSAGE_BYTES {
            return Err(Error::TooLarge(b.len()));
        }
        Ok(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn roundtrip(src: &str) -> Message {
        let m = Message::parse(src.as_bytes()).unwrap();
        let again: Value = serde_json::from_slice(&m.to_bytes().unwrap()).unwrap();
        assert_eq!(again, serde_json::from_str::<Value>(src).unwrap());
        m
    }

    #[test]
    fn topics() {
        assert_eq!(req_topic("home", "abc"), "ahb/home/req/abc");
        assert_eq!(req_filter("home"), "ahb/home/req/+");
        assert_eq!(rule_thing("my-home-1"), "my_home_1");
        assert_eq!(
            ingest_topic("my-home", Kind::Resp),
            "$aws/rules/ahb_my_home_resp"
        );
        assert_eq!(ingest_topic("k", Kind::State), "$aws/rules/ahb_k_state");
        assert_eq!(ingest_topic("k", Kind::Disc), "$aws/rules/ahb_k_disc");
        assert_eq!(ingest_topic("k", Kind::Hb), "$aws/rules/ahb_k_hb");
    }

    #[test]
    fn thing_validation() {
        assert!(validate_thing("home").is_ok());
        assert!(validate_thing("a-1").is_ok());
        assert!(validate_thing(&"a".repeat(64)).is_ok());
        assert!(validate_thing("").is_err());
        assert!(validate_thing(&"a".repeat(65)).is_err());
        assert!(validate_thing("Home").is_err());
        assert!(validate_thing("a_b").is_err());
        assert!(validate_thing("a/b").is_err());
    }

    #[test]
    fn endpoint_entity() {
        assert_eq!(endpoint_to_entity("light#kueche"), "light.kueche");
        assert_eq!(entity_to_endpoint("light.kueche"), "light#kueche");
        assert_eq!(
            entity_to_endpoint(&endpoint_to_entity("switch#pc_office")),
            "switch#pc_office"
        );
    }

    #[test]
    fn hash_is_stable() {
        let a = vec![
            json!({"endpointId":"light#a","x":1}),
            json!({"endpointId":"b"}),
        ];
        assert_eq!(discovery_hash(&a), discovery_hash(&a.clone()));
        assert_eq!(discovery_hash(&a).len(), 64);
        assert_ne!(discovery_hash(&a), discovery_hash(&a[..1]));
        // sha256 of "[]"
        assert_eq!(
            discovery_hash(&[]),
            "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
        );
    }

    #[test]
    fn redact() {
        let d = json!({"directive":{
            "endpoint":{"endpointId":"x","scope":{"type":"BearerToken","token":"secret"}},
            "payload":{"scope":{"token":"s2"},"grantee":{"token":"s3"},"grant":{"code":"s4","type":"OAuth2.AuthorizationCode"}}}});
        let r = redact_directive(d);
        assert_eq!(r["directive"]["endpoint"]["scope"]["token"], "bridge");
        assert_eq!(r["directive"]["endpoint"]["scope"]["type"], "BearerToken");
        assert_eq!(r["directive"]["payload"]["scope"]["token"], "bridge");
        assert_eq!(r["directive"]["payload"]["grantee"]["token"], "bridge");
        assert_eq!(r["directive"]["payload"]["grant"]["code"], "bridge");
        assert_eq!(
            r["directive"]["payload"]["grant"]["type"],
            "OAuth2.AuthorizationCode"
        );
        // no panic on missing or oddly typed paths
        for v in [
            json!({}),
            json!(null),
            json!({"directive":5}),
            json!({"directive":{"payload":[]}}),
        ] {
            let _ = redact_directive(v);
        }
        assert_eq!(redact_directive(json!({"a":1})), json!({"a":1}));
    }

    #[test]
    fn rt_request() {
        let m = roundtrip(
            r#"{"v":1,"type":"request","id":"m1","caller":"alice","ts":1765300000000,"directive":{"header":{"name":"TurnOn"},"endpoint":{"scope":{"token":"bridge"}}}}"#,
        );
        assert!(matches!(m, Message::Request(ref r) if r.caller == "alice"));
        assert_eq!(
            m,
            Message::request(
                "m1",
                "alice",
                1765300000000,
                json!({"header":{"name":"TurnOn"},"endpoint":{"scope":{"token":"bridge"}}})
            )
        );
    }

    #[test]
    fn rt_response() {
        let m = roundtrip(
            r#"{"v":1,"type":"response","thing":"home","id":"m1","ok":true,"ms":42,"response":{"event":{}}}"#,
        );
        assert_eq!(
            m,
            Message::response_ok("home", "m1", 42, json!({"event":{}}))
        );
        let e = roundtrip(
            r#"{"v":1,"type":"response","thing":"home","id":"m1","ok":false,"ms":3,"error":"ha_unreachable"}"#,
        );
        assert_eq!(e, Message::response_err("home", "m1", 3, "ha_unreachable"));
        let s = String::from_utf8(e.to_bytes().unwrap()).unwrap();
        assert!(!s.contains("\"response\":"));
    }

    #[test]
    fn rt_state() {
        let m = roundtrip(
            r#"{"v":1,"type":"state","thing":"home","endpoint_id":"light#kueche","ts":1765300000000,"report":{"event":{"header":{"name":"StateReport"}}}}"#,
        );
        assert!(matches!(m, Message::State(ref s) if s.endpoint_id == "light#kueche"));
    }

    #[test]
    fn rt_discovery() {
        let m = roundtrip(
            r#"{"v":1,"type":"discovery","thing":"home","ts":1765300000000,"hash":"abc","endpoints":[{"endpointId":"light#kueche"}],"visibility":{"light#kueche":["alice","bob"],"switch#pc_office":["alice"]}}"#,
        );
        match m {
            Message::Discovery(ref d) => {
                assert_eq!(d.visibility["switch#pc_office"], vec!["alice"]);
                assert_eq!(d.endpoints.len(), 1);
            }
            _ => panic!(),
        }
        // old messages have no `reannounce`; false is not serialised
        match &m {
            Message::Discovery(d) => assert!(!d.reannounce),
            _ => panic!(),
        }
        let r = Message::discovery_reannounce("home", 1, vec![], BTreeMap::new());
        let text = serde_json::to_string(&r).unwrap();
        assert!(text.contains(r#""reannounce":true"#));
        let plain = Message::discovery("home", 1, vec![], BTreeMap::new());
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains("reannounce")
        );
        let c = Message::discovery("home", 1, vec![json!({"a":1})], BTreeMap::new());
        match c {
            Message::Discovery(d) => assert_eq!(d.hash, discovery_hash(&d.endpoints)),
            _ => panic!(),
        }
    }

    #[test]
    fn rt_account() {
        let m = roundtrip(
            r#"{"v":1,"type":"account","caller":"acct-3f9a1c0b7d2e","name":"Bob","email":"b@example.org","ts":1765300000000}"#,
        );
        assert_eq!(
            m,
            Message::account(
                "acct-3f9a1c0b7d2e",
                Some("Bob"),
                Some("b@example.org"),
                1765300000000
            )
        );
        let m = roundtrip(r#"{"v":1,"type":"account","caller":"acct-1","ts":1}"#);
        assert_eq!(m, Message::account("acct-1", None, None, 1));
    }

    #[test]
    fn rt_heartbeat() {
        let m = roundtrip(
            r#"{"v":1,"type":"heartbeat","thing":"home","ts":1765300000000,"version":"0.1.0"}"#,
        );
        assert_eq!(m, Message::heartbeat("home", 1765300000000, "0.1.0"));
    }

    #[test]
    fn parse_errors() {
        assert!(matches!(
            Message::parse(br#"{"v":2,"type":"heartbeat","thing":"k","ts":1,"version":"x"}"#),
            Err(Error::UnsupportedVersion(_))
        ));
        assert!(matches!(
            Message::parse(br#"{"type":"heartbeat"}"#),
            Err(Error::UnsupportedVersion(_))
        ));
        assert!(matches!(Message::parse(b"not json"), Err(Error::Json(_))));
        assert!(matches!(
            Message::parse(br#"{"v":1,"type":"nope"}"#),
            Err(Error::Json(_))
        ));
        assert!(matches!(
            Message::parse(&vec![b' '; MAX_MESSAGE_BYTES + 1]),
            Err(Error::TooLarge(_))
        ));
        let big = Message::state("k", "e", 1, json!("x".repeat(MAX_MESSAGE_BYTES)));
        assert!(matches!(big.to_bytes(), Err(Error::TooLarge(_))));
        assert_eq!(VERSION, 1);
    }
}
