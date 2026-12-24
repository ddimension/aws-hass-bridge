//! Alexa Smart Home requests: caller check, Discover, ReportState, AcceptGrant and
//! control directives forwarded to the bridge.

use crate::Error;
use crate::env::{
    Aws, Ctx, DISC_PK, DISC_VERSION_FIELD, DISC_VERSION_PK, LWA_TOKEN_URL, PROFILE_URL, Web,
    new_message_id,
};
use ahb_protocol::{Message, VERSION, redact_directive, req_topic};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{info, warn};

/// Failure that is reported to Alexa as an `ErrorResponse`.
#[derive(Debug)]
pub struct AlexaErr {
    pub typ: &'static str,
    pub msg: String,
}

impl AlexaErr {
    fn new(typ: &'static str, msg: impl Into<String>) -> Self {
        AlexaErr {
            typ,
            msg: msg.into(),
        }
    }

    fn internal(e: Error) -> Self {
        AlexaErr::new("INTERNAL_ERROR", e.to_string())
    }
}

type Items = HashMap<String, Value>;

/// Builds an `ErrorResponse`.
pub fn error_response(
    seed: u64,
    typ: &str,
    msg: &str,
    correlation: Option<&str>,
    endpoint_id: Option<&str>,
) -> Value {
    let namespace = if typ == "ACCEPT_GRANT_FAILED" {
        "Alexa.Authorization"
    } else {
        "Alexa"
    };
    let mut header = json!({"namespace": namespace, "name": "ErrorResponse",
        "messageId": new_message_id(seed), "payloadVersion": "3"});
    if let Some(c) = correlation {
        header["correlationToken"] = json!(c);
    }
    let mut event = json!({"header": header, "payload": {"type": typ, "message": msg}});
    if let Some(e) = endpoint_id {
        event["endpoint"] = json!({"endpointId": e});
    }
    json!({"event": event})
}

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// `endpoint.scope.token`, else `payload.scope.token`, else `payload.grantee.token`.
pub fn extract_token(d: &Value) -> Option<&str> {
    [
        "/endpoint/scope/token",
        "/payload/scope/token",
        "/payload/grantee/token",
    ]
    .iter()
    .find_map(|p| d.pointer(p).and_then(Value::as_str))
    .filter(|t| !t.is_empty())
}

pub async fn handle<A: Aws, W: Web>(ctx: &Ctx<A, W>, event: Value) -> Value {
    let t0 = Instant::now();
    let h = &event["directive"]["header"];
    let s = |v: &Value| v.as_str().unwrap_or("-").to_string();
    let (ns, name, id) = (s(&h["namespace"]), s(&h["name"]), s(&h["messageId"]));
    let endpoint = event["directive"]["endpoint"]["endpointId"]
        .as_str()
        .unwrap_or("-")
        .to_string();
    let mut caller = None;
    let (resp, result) = match process(ctx, &event, &mut caller).await {
        Ok(v) => (v, "ok"),
        Err(e) => {
            warn!(id, ns, name, endpoint, reason = %e.msg, "alexa request failed: {}", e.typ);
            let correlation = h["correlationToken"].as_str();
            let ep = event["directive"]["endpoint"]["endpointId"].as_str();
            (
                error_response(ctx.now_ms(), e.typ, &e.msg, correlation, ep),
                e.typ,
            )
        }
    };
    let ms = t0.elapsed().as_millis() as u64;
    info!(
        id,
        caller = caller.as_deref().unwrap_or("-"),
        ns,
        name,
        endpoint,
        result,
        ms,
        "alexa request"
    );
    resp
}

async fn process<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    event: &Value,
    caller_out: &mut Option<String>,
) -> Result<Value, AlexaErr> {
    let d = event
        .get("directive")
        .ok_or_else(|| AlexaErr::new("INVALID_DIRECTIVE", "no directive"))?;
    let hdr = |k: &str| d["header"][k].as_str().unwrap_or("");
    let (ns, name) = (hdr("namespace"), hdr("name"));
    let endpoint_id = d["endpoint"]["endpointId"].as_str();
    let token = extract_token(d).ok_or_else(|| {
        AlexaErr::new(
            "INVALID_AUTHORIZATION_CREDENTIAL",
            "no access token in directive",
        )
    })?;
    let is_grant = ns == "Alexa.Authorization" && name == "AcceptGrant";

    let tok_key = format!("tok#{}", sha256_hex(token));
    let mut pks = vec!["hb".to_string(), DISC_VERSION_PK.to_string()];
    if let Some(e) = endpoint_id {
        pks.push(format!("state#{e}"));
    }
    let (cached, items) = if is_grant {
        (ctx.aws.get_item(&tok_key).await, Ok(Items::new()))
    } else {
        tokio::join!(ctx.aws.get_item(&tok_key), ctx.aws.batch_get(&pks))
    };
    let cached = cached.map_err(AlexaErr::internal)?;
    let caller = match cached.as_ref().and_then(|i| i["caller"].as_str()) {
        Some(c) => c.to_string(),
        None => resolve_caller(ctx, token, &tok_key).await?,
    };
    *caller_out = Some(caller.clone());
    let mut items = items.map_err(AlexaErr::internal)?;
    if !is_grant {
        let ver = items
            .get(DISC_VERSION_PK)
            .and_then(|v| v[DISC_VERSION_FIELD].as_str())
            .map(str::to_string);
        if let Some(d) = ctx.disc(ver.as_deref()).await.map_err(AlexaErr::internal)? {
            items.insert(DISC_PK.to_string(), (*d).clone());
        }
    }
    let now = ctx.now_ms();

    match (ns, name) {
        ("Alexa.Discovery", "Discover") => Ok(discover(&items, &caller)),
        ("Alexa", "ReportState") => report_state(ctx, d, &items, &caller, now),
        ("Alexa.Authorization", "AcceptGrant") => accept_grant(ctx, d, &caller).await,
        _ => control(ctx, d, &items, &caller, now).await,
    }
}

/// Maps an LWA access token to a caller (profile lookup, then the SSM `callers` map).
async fn resolve_caller<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    token: &str,
    tok_key: &str,
) -> Result<String, AlexaErr> {
    let invalid = |m: &str| AlexaErr::new("INVALID_AUTHORIZATION_CREDENTIAL", m);
    let r = ctx
        .web
        .get_bearer(PROFILE_URL, token)
        .await
        .map_err(AlexaErr::internal)?;
    match r.status {
        200 => {}
        400..=499 => return Err(invalid("access token rejected by Login with Amazon")),
        s => {
            return Err(AlexaErr::new(
                "INTERNAL_ERROR",
                format!("profile lookup HTTP {s}"),
            ));
        }
    }
    let user_id = r.body["user_id"]
        .as_str()
        .ok_or_else(|| invalid("profile without user_id"))?;
    let secrets = ctx.secrets().await.map_err(AlexaErr::internal)?;
    let caller = match secrets.callers.get(user_id) {
        Some(c) => c.clone(),
        None if ctx.cfg.auto_approve_linking => {
            let caller = format!("acct-{}", &sha256_hex(user_id)[..12]);
            register_account(ctx, &caller, &r.body).await;
            caller
        }
        None => {
            return Err(invalid(&format!(
                "amazon account {user_id} is not configured"
            )));
        }
    };
    let item = json!({"pk": tok_key, "caller": caller, "ttl": ctx.now_s() + 3600});
    if let Err(e) = ctx.aws.put_item(&item).await {
        warn!(reason = %e, "could not cache token");
    }
    Ok(caller)
}

/// Stores the `acct#` item and tells the bridge about an auto-approved account. Failures only warn.
async fn register_account<A: Aws, W: Web>(ctx: &Ctx<A, W>, caller: &str, profile: &Value) {
    let name = profile["name"].as_str().filter(|s| !s.is_empty());
    let email = profile["email"].as_str().filter(|s| !s.is_empty());
    let mut item =
        json!({"pk": format!("acct#{caller}"), "caller": caller, "last_seen": ctx.now_s()});
    if let Some(n) = name {
        item["name"] = json!(n);
    }
    if let Some(e) = email {
        item["email"] = json!(e);
    }
    if let Err(e) = ctx.aws.put_item(&item).await {
        warn!(reason = %e, "could not store account item");
    }
    match Message::account(caller, name, email, ctx.now_ms()).to_bytes() {
        Ok(payload) => {
            if let Err(e) = ctx
                .aws
                .publish(&req_topic(&ctx.cfg.thing, caller), payload)
                .await
            {
                warn!(reason = %e, "could not publish account message");
            }
        }
        Err(e) => warn!(reason = %e, "could not encode account message"),
    }
    info!(caller, "account auto-approved");
}

fn hb_stale(items: &Items, now_ms: u64, max_age_s: u64) -> bool {
    match items.get("hb").and_then(|h| h["ts"].as_u64()) {
        Some(ts) => now_ms.saturating_sub(ts) > max_age_s * 1000,
        None => true,
    }
}

fn is_visible(items: &Items, endpoint_id: &str, caller: &str) -> bool {
    items
        .get("disc")
        .and_then(|d| d["visibility"][endpoint_id].as_array())
        .is_some_and(|l| l.iter().any(|c| c.as_str() == Some(caller)))
}

fn discover(items: &Items, caller: &str) -> Value {
    let endpoints: Vec<Value> = items
        .get("disc")
        .and_then(|d| d["endpoints"].as_array())
        .into_iter()
        .flatten()
        .filter(|e| {
            e["endpointId"]
                .as_str()
                .is_some_and(|id| is_visible(items, id, caller))
        })
        .cloned()
        .collect();
    json!({"event": {
        "header": {"namespace": "Alexa.Discovery", "name": "Discover.Response",
            "messageId": new_message_id(endpoints.len() as u64), "payloadVersion": "3"},
        "payload": {"endpoints": endpoints}}})
}

fn report_state<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    d: &Value,
    items: &Items,
    caller: &str,
    now: u64,
) -> Result<Value, AlexaErr> {
    if hb_stale(items, now, ctx.cfg.heartbeat_max_age_s) {
        return Err(AlexaErr::new("BRIDGE_UNREACHABLE", "heartbeat is stale"));
    }
    let endpoint_id = d["endpoint"]["endpointId"]
        .as_str()
        .ok_or_else(|| AlexaErr::new("NO_SUCH_ENDPOINT", "no endpoint in directive"))?;
    if !is_visible(items, endpoint_id, caller) {
        return Err(AlexaErr::new("NO_SUCH_ENDPOINT", "endpoint is not visible"));
    }
    let mut report = items
        .get(&format!("state#{endpoint_id}"))
        .and_then(|s| s.get("report"))
        .filter(|r| r["event"]["header"].is_object())
        .cloned()
        .ok_or_else(|| AlexaErr::new("ENDPOINT_UNREACHABLE", "no cached state"))?;
    let header = &mut report["event"]["header"];
    header["messageId"] = json!(new_message_id(now));
    match d["header"]["correlationToken"].as_str() {
        Some(c) => header["correlationToken"] = json!(c),
        None => {
            if let Some(h) = header.as_object_mut() {
                h.remove("correlationToken");
            }
        }
    }
    report["event"]["endpoint"] = d["endpoint"].clone();
    Ok(report)
}

async fn accept_grant<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    d: &Value,
    caller: &str,
) -> Result<Value, AlexaErr> {
    let fail = |m: &str| AlexaErr::new("ACCEPT_GRANT_FAILED", m);
    let code = d["payload"]["grant"]["code"]
        .as_str()
        .ok_or_else(|| fail("no grant code"))?;
    let secrets = ctx.secrets().await.map_err(AlexaErr::internal)?;
    let r = ctx
        .web
        .post_form(
            LWA_TOKEN_URL,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", &secrets.client_id),
                ("client_secret", &secrets.client_secret),
            ],
        )
        .await
        .map_err(|e| fail(&e.to_string()))?;
    let (access, refresh) = match (
        r.status,
        r.body["access_token"].as_str(),
        r.body["refresh_token"].as_str(),
    ) {
        (200, Some(a), Some(rt)) => (a, rt),
        (s, _, _) => return Err(fail(&format!("token exchange failed: HTTP {s}"))),
    };
    let expires_in = r.body["expires_in"].as_u64().unwrap_or(3600);
    let item = json!({"pk": format!("grant#{caller}"), "refresh_token": refresh,
        "access_token": access, "expires_at": ctx.now_s() + expires_in});
    ctx.aws
        .put_item(&item)
        .await
        .map_err(|e| fail(&e.to_string()))?;
    let mut header = json!({"namespace": "Alexa.Authorization", "name": "AcceptGrant.Response",
        "messageId": new_message_id(ctx.now_ms()), "payloadVersion": "3"});
    if let Some(c) = d["header"]["correlationToken"].as_str() {
        header["correlationToken"] = json!(c);
    }
    Ok(json!({"event": {"header": header, "payload": {}}}))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

async fn control<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    d: &Value,
    items: &Items,
    caller: &str,
    now: u64,
) -> Result<Value, AlexaErr> {
    if hb_stale(items, now, ctx.cfg.heartbeat_max_age_s) {
        return Err(AlexaErr::new("BRIDGE_UNREACHABLE", "heartbeat is stale"));
    }
    if let Some(e) = d["endpoint"]["endpointId"].as_str()
        && !is_visible(items, e, caller)
    {
        return Err(AlexaErr::new("NO_SUCH_ENDPOINT", "endpoint is not visible"));
    }
    let id = d["header"]["messageId"].as_str().unwrap_or("");
    if !valid_id(id) {
        return Err(AlexaErr::new("INVALID_DIRECTIVE", "invalid messageId"));
    }
    let scope = d.pointer("/endpoint/scope").cloned();

    let mut redacted = redact_directive(json!({"directive": d}));
    let directive = redacted["directive"].take();
    let msg = Message::request(id, caller, now, directive);
    let payload = msg
        .to_bytes()
        .map_err(|e| AlexaErr::new("INTERNAL_ERROR", e.to_string()))?;
    ctx.aws
        .publish(&req_topic(&ctx.cfg.thing, id), payload)
        .await
        .map_err(AlexaErr::internal)?;

    let resp = wait_response(ctx, id).await?;
    if !resp.ok {
        let (typ, err) = match resp.error.as_deref().unwrap_or("") {
            e @ ("stale" | "ha_unreachable") => ("BRIDGE_UNREACHABLE", e),
            e @ "forbidden" => ("NO_SUCH_ENDPOINT", e),
            e @ "endpoint_unreachable" => ("ENDPOINT_UNREACHABLE", e),
            e @ "invalid_directive" => ("INVALID_DIRECTIVE", e),
            e => ("INTERNAL_ERROR", if e.is_empty() { "unknown" } else { e }),
        };
        return Err(AlexaErr::new(typ, format!("bridge error: {err}")));
    }
    let mut out = resp
        .response
        .filter(|r| r["event"]["header"].is_object())
        .ok_or_else(|| AlexaErr::new("INTERNAL_ERROR", "response without event"))?;
    if let Some(scope) = scope
        && let Some(ep) = out["event"]["endpoint"].as_object_mut()
    {
        ep.insert("scope".into(), scope);
    }
    Ok(out)
}

/// Polls `resp#<id>` with backoff 25, 50, 75, 100 ms, then every 150 ms until the timeout.
async fn wait_response<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    id: &str,
) -> Result<ahb_protocol::Response, AlexaErr> {
    let timeout = Duration::from_millis(ctx.cfg.response_timeout_ms);
    let start = Instant::now();
    let key = format!("resp#{id}");
    let mut delays = [25u64, 50, 75, 100].into_iter();
    loop {
        let delay = Duration::from_millis(delays.next().unwrap_or(150));
        let left = timeout.saturating_sub(start.elapsed());
        tokio::time::sleep(delay.min(left)).await;
        match ctx.aws.get_item(&key).await {
            Ok(Some(item)) => match serde_json::from_value::<Message>(item) {
                Ok(Message::Response(r)) if r.v == VERSION => return Ok(r),
                _ => return Err(AlexaErr::new("INTERNAL_ERROR", "malformed bridge response")),
            },
            Ok(None) => {}
            Err(e) => warn!(reason = %e, "polling for response failed"),
        }
        if start.elapsed() >= timeout {
            return Err(AlexaErr::new(
                "BRIDGE_UNREACHABLE",
                "no response from bridge in time",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use std::sync::atomic::Ordering;

    fn directive(ns: &str, name: &str, endpoint: Option<&str>, token: &str, id: &str) -> Value {
        let mut d = json!({"directive": {
            "header": {"namespace": ns, "name": name, "messageId": id,
                "correlationToken": "corr", "payloadVersion": "3"},
            "payload": {}}});
        if let Some(e) = endpoint {
            d["directive"]["endpoint"] =
                json!({"endpointId": e, "scope": {"type": "BearerToken", "token": token}});
        } else {
            d["directive"]["payload"]["scope"] = json!({"type": "BearerToken", "token": token});
        }
        d
    }

    fn err_type(v: &Value) -> String {
        assert_eq!(v["event"]["header"]["name"], "ErrorResponse");
        v["event"]["payload"]["type"].as_str().unwrap().to_string()
    }

    fn state_report(power: &str) -> Value {
        json!({"event":{"header":{"namespace":"Alexa","name":"StateReport","messageId":"old","correlationToken":"x","payloadVersion":"3"},
            "endpoint":{"endpointId":"light#a"},"payload":{}},
            "context":{"properties":[{"namespace":"Alexa.PowerController","name":"powerState","value":power,"timeOfSample":"t"}]}})
    }

    #[test]
    fn token_extraction() {
        let t = |v: Value| extract_token(&v).map(String::from);
        assert_eq!(
            t(json!({"endpoint":{"scope":{"token":"a"}},"payload":{"scope":{"token":"b"}}})),
            Some("a".into())
        );
        assert_eq!(
            t(json!({"payload":{"scope":{"token":"b"}}})),
            Some("b".into())
        );
        assert_eq!(
            t(json!({"payload":{"grantee":{"token":"c"}}})),
            Some("c".into())
        );
        assert_eq!(t(json!({"payload":{}})), None);
    }

    #[test]
    fn error_shape() {
        let e = error_response(1, "NO_SUCH_ENDPOINT", "m", Some("c"), Some("light#a"));
        assert_eq!(e["event"]["header"]["namespace"], "Alexa");
        assert_eq!(e["event"]["header"]["correlationToken"], "c");
        assert_eq!(e["event"]["header"]["payloadVersion"], "3");
        assert_eq!(e["event"]["endpoint"], json!({"endpointId":"light#a"}));
        assert_eq!(
            e["event"]["payload"],
            json!({"type":"NO_SUCH_ENDPOINT","message":"m"})
        );
        let e = error_response(1, "INTERNAL_ERROR", "m", None, None);
        assert!(e["event"]["header"].get("correlationToken").is_none());
        assert!(e["event"].get("endpoint").is_none());
    }

    #[tokio::test]
    async fn caller_cache_hit_does_not_call_amazon() {
        let h = harness();
        seed(&h);
        let r = handle(
            &h.ctx,
            directive("Alexa.Discovery", "Discover", None, "tok1", "m1"),
        )
        .await;
        assert_eq!(r["event"]["header"]["name"], "Discover.Response");
        assert!(h.ctx.web.calls.lock().unwrap().is_empty());
        assert_eq!(h.ctx.aws.ssm_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn discovery_item_reused_while_version_matches() {
        async fn count(h: &Harness) -> usize {
            let r = handle(
                &h.ctx,
                directive("Alexa.Discovery", "Discover", None, "tok1", "m"),
            )
            .await;
            r["event"]["payload"]["endpoints"].as_array().unwrap().len()
        }
        let h = harness();
        seed(&h);
        assert_eq!(count(&h).await, 2);
        // a changed item without a new version is not read again
        let mut d = h.ctx.aws.get("disc").unwrap();
        d["endpoints"].as_array_mut().unwrap().pop();
        h.ctx.aws.put(d.clone());
        assert_eq!(count(&h).await, 2);
        // new version: read again
        d["ver"] = json!("v2");
        h.ctx.aws.put(d);
        h.ctx.aws.put(json!({"pk":"discv","ver":"v2"}));
        assert_eq!(count(&h).await, 1);
    }

    #[tokio::test]
    async fn caller_miss_resolves_via_profile_and_caches() {
        let h = harness();
        seed(&h);
        h.ctx
            .web
            .answer(PROFILE_URL, 200, json!({"user_id":"amzn1.account.B"}));
        let r = handle(
            &h.ctx,
            directive("Alexa.Discovery", "Discover", None, "tok2", "m1"),
        )
        .await;
        // bob sees only light#a
        let ids: Vec<_> = r["event"]["payload"]["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["endpointId"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["light#a"]);
        let calls = h.ctx.web.calls_to(PROFILE_URL);
        assert_eq!(calls[0].2.as_deref(), Some("tok2"));
        let cached = h.ctx.aws.get(&format!("tok#{}", sha("tok2"))).unwrap();
        assert_eq!(cached["caller"], "bob");
        assert_eq!(cached["ttl"], NOW_MS / 1000 + 3600);
        // second call: cache hit, no more profile lookups, SSM read once
        handle(
            &h.ctx,
            directive("Alexa.Discovery", "Discover", None, "tok2", "m2"),
        )
        .await;
        assert_eq!(h.ctx.web.calls_to(PROFILE_URL).len(), 1);
        assert_eq!(h.ctx.aws.ssm_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unknown_account_and_rejected_token() {
        let h = harness();
        seed(&h);
        h.ctx
            .web
            .answer(PROFILE_URL, 200, json!({"user_id":"amzn1.account.X"}));
        let r = handle(
            &h.ctx,
            directive("Alexa.Discovery", "Discover", None, "tok3", "m1"),
        )
        .await;
        assert_eq!(err_type(&r), "INVALID_AUTHORIZATION_CREDENTIAL");
        assert!(h.ctx.aws.get(&format!("tok#{}", sha("tok3"))).is_none());

        let h = harness();
        seed(&h);
        h.ctx
            .web
            .answer(PROFILE_URL, 401, json!({"error":"invalid_token"}));
        let r = handle(
            &h.ctx,
            directive("Alexa.Discovery", "Discover", None, "tok4", "m1"),
        )
        .await;
        assert_eq!(err_type(&r), "INVALID_AUTHORIZATION_CREDENTIAL");

        let r = handle(&h.ctx, json!({"directive":{"header":{"namespace":"Alexa","name":"ReportState","messageId":"m"},"payload":{}}})).await;
        assert_eq!(err_type(&r), "INVALID_AUTHORIZATION_CREDENTIAL");
    }

    #[tokio::test]
    async fn unknown_account_auto_approved() {
        let mut h = harness();
        h.ctx.cfg.auto_approve_linking = true;
        seed(&h);
        h.ctx.web.answer(
            PROFILE_URL,
            200,
            json!({"user_id":"amzn1.account.X","name":"Neu","email":"n@example.org"}),
        );
        let r = handle(
            &h.ctx,
            directive("Alexa.Discovery", "Discover", None, "tok3", "m1"),
        )
        .await;
        assert_eq!(r["event"]["payload"]["endpoints"], json!([]));
        let caller = format!("acct-{}", &sha("amzn1.account.X")[..12]);
        let a = h.ctx.aws.get(&format!("acct#{caller}")).unwrap();
        assert_eq!(a["caller"], caller.as_str());
        assert_eq!(a["name"], "Neu");
        assert_eq!(a["email"], "n@example.org");
        assert_eq!(a["last_seen"], NOW_MS / 1000);
        let t = h.ctx.aws.get(&format!("tok#{}", sha("tok3"))).unwrap();
        assert_eq!(t["caller"], caller.as_str());
        let p = h.ctx.aws.published.lock().unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].0, format!("ahb/home/req/{caller}"));
        assert_eq!(p[0].1["type"], "account");
        assert_eq!(p[0].1["caller"], caller.as_str());
        assert_eq!(p[0].1["name"], "Neu");
        assert_eq!(p[0].1["email"], "n@example.org");
        assert_eq!(p[0].1["ts"], NOW_MS);
    }

    #[tokio::test]
    async fn accept_grant_unknown_account_auto_approved() {
        let mut h = harness();
        h.ctx.cfg.auto_approve_linking = true;
        seed(&h);
        h.ctx
            .web
            .answer(PROFILE_URL, 200, json!({"user_id":"amzn1.account.X"}));
        h.ctx.web.answer(LWA_TOKEN_URL, 200,
            json!({"access_token":"AT","refresh_token":"RT","expires_in":3600,"token_type":"bearer"}));
        let mut d = grant_directive();
        d["directive"]["payload"]["grantee"]["token"] = json!("tok9");
        let r = handle(&h.ctx, d).await;
        assert_eq!(r["event"]["header"]["name"], "AcceptGrant.Response");
        let caller = format!("acct-{}", &sha("amzn1.account.X")[..12]);
        assert_eq!(
            h.ctx.aws.get(&format!("grant#{caller}")).unwrap()["refresh_token"],
            "RT"
        );
    }

    #[tokio::test]
    async fn discover_without_disc_is_empty() {
        let h = harness();
        h.ctx
            .aws
            .put(json!({"pk": format!("tok#{}", sha("tok1")), "caller":"alice"}));
        let r = handle(
            &h.ctx,
            directive("Alexa.Discovery", "Discover", None, "tok1", "m1"),
        )
        .await;
        assert_eq!(r["event"]["header"]["namespace"], "Alexa.Discovery");
        assert_eq!(r["event"]["payload"]["endpoints"], json!([]));
    }

    #[tokio::test]
    async fn discover_filters_by_caller() {
        let h = harness();
        seed(&h);
        let r = handle(
            &h.ctx,
            directive("Alexa.Discovery", "Discover", None, "tok1", "m1"),
        )
        .await;
        assert_eq!(r["event"]["header"]["payloadVersion"], "3");
        assert_eq!(
            r["event"]["payload"]["endpoints"].as_array().unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn report_state_cases() {
        let h = harness();
        seed(&h);
        h.ctx
            .aws
            .put(json!({"pk":"state#light#a","report":state_report("ON")}));
        let rs = |ep| directive("Alexa", "ReportState", Some(ep), "tok1", "m1");

        // happy path: cached report with the request's correlation token and endpoint
        let r = handle(&h.ctx, rs("light#a")).await;
        assert_eq!(r["event"]["header"]["name"], "StateReport");
        assert_eq!(r["event"]["header"]["correlationToken"], "corr");
        assert_ne!(r["event"]["header"]["messageId"], "old");
        assert_eq!(r["event"]["endpoint"]["scope"]["token"], "tok1");
        assert_eq!(r["context"]["properties"][0]["value"], "ON");

        // no cached state
        assert_eq!(
            err_type(&handle(&h.ctx, rs("switch#b")).await),
            "ENDPOINT_UNREACHABLE"
        );

        // not visible to the caller (alice token, unknown endpoint)
        assert_eq!(
            err_type(&handle(&h.ctx, rs("light#zzz")).await),
            "NO_SUCH_ENDPOINT"
        );

        // cached ErrorResponse is returned with the request's correlation token
        let cached = error_response(
            5,
            "ENDPOINT_UNREACHABLE",
            "off",
            Some("other"),
            Some("switch#b"),
        );
        h.ctx
            .aws
            .put(json!({"pk":"state#switch#b","report":cached}));
        let r = handle(&h.ctx, rs("switch#b")).await;
        assert_eq!(err_type(&r), "ENDPOINT_UNREACHABLE");
        assert_eq!(r["event"]["header"]["correlationToken"], "corr");
        assert_eq!(r["event"]["endpoint"]["endpointId"], "switch#b");

        // stale heartbeat wins over everything
        h.clock
            .store(NOW_MS + 181_000 - 1000 + 1000, Ordering::SeqCst);
        assert_eq!(
            err_type(&handle(&h.ctx, rs("light#a")).await),
            "BRIDGE_UNREACHABLE"
        );
    }

    #[tokio::test]
    async fn heartbeat_missing_is_stale() {
        let h = harness();
        seed(&h);
        h.ctx.aws.items.lock().unwrap().remove("hb");
        let r = handle(
            &h.ctx,
            directive("Alexa", "ReportState", Some("light#a"), "tok1", "m1"),
        )
        .await;
        assert_eq!(err_type(&r), "BRIDGE_UNREACHABLE");
    }

    #[tokio::test]
    async fn report_state_not_visible_for_other_caller() {
        let h = harness();
        seed(&h);
        // bob may not see switch#b
        h.ctx
            .aws
            .put(json!({"pk": format!("tok#{}", sha("tokb")), "caller":"bob"}));
        h.ctx
            .aws
            .put(json!({"pk":"state#switch#b","report":state_report("ON")}));
        let r = handle(
            &h.ctx,
            directive("Alexa", "ReportState", Some("switch#b"), "tokb", "m1"),
        )
        .await;
        assert_eq!(err_type(&r), "NO_SUCH_ENDPOINT");
    }

    fn ctl(ep: &str) -> Value {
        let mut d = directive("Alexa.PowerController", "TurnOn", Some(ep), "tok1", "req-1");
        d["directive"]["payload"] = json!({});
        d
    }

    fn bridge_reply(ok: bool, error: Option<&str>) -> Value {
        let mut m = json!({"pk":"resp#req-1","v":1,"type":"response","thing":"home","id":"req-1","ok":ok,"ms":40});
        if ok {
            m["response"] = json!({"event":{"header":{"namespace":"Alexa","name":"Response","messageId":"x","correlationToken":"corr","payloadVersion":"3"},
                "endpoint":{"scope":{"type":"BearerToken","token":"bridge"},"endpointId":"light#a"},"payload":{}},
                "context":{"properties":[]}});
        }
        if let Some(e) = error {
            m["error"] = json!(e);
        }
        m
    }

    #[tokio::test(start_paused = true)]
    async fn control_happy_path() {
        let h = harness();
        seed(&h);
        *h.ctx.aws.reply.lock().unwrap() = Some((bridge_reply(true, None), 3));
        let r = handle(&h.ctx, ctl("light#a")).await;
        assert_eq!(r["event"]["header"]["name"], "Response");
        assert_eq!(r["event"]["endpoint"]["scope"]["token"], "tok1");
        let p = h.ctx.aws.published.lock().unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].0, "ahb/home/req/req-1");
        assert_eq!(p[0].1["type"], "request");
        assert_eq!(p[0].1["caller"], "alice");
        assert_eq!(p[0].1["id"], "req-1");
        assert_eq!(p[0].1["ts"], NOW_MS);
        assert_eq!(p[0].1["directive"]["endpoint"]["scope"]["token"], "bridge");
        assert_eq!(p[0].1["directive"]["header"]["name"], "TurnOn");
        assert!(!p[0].1.to_string().contains("tok1"));
    }

    #[tokio::test(start_paused = true)]
    async fn control_error_mapping() {
        for (err, want) in [
            ("stale", "BRIDGE_UNREACHABLE"),
            ("ha_unreachable", "BRIDGE_UNREACHABLE"),
            ("forbidden", "NO_SUCH_ENDPOINT"),
            ("endpoint_unreachable", "ENDPOINT_UNREACHABLE"),
            ("invalid_directive", "INVALID_DIRECTIVE"),
            ("ha_http_500", "INTERNAL_ERROR"),
            ("whatever", "INTERNAL_ERROR"),
        ] {
            let h = harness();
            seed(&h);
            *h.ctx.aws.reply.lock().unwrap() = Some((bridge_reply(false, Some(err)), 0));
            let r = handle(&h.ctx, ctl("light#a")).await;
            assert_eq!(err_type(&r), want, "{err}");
            assert_eq!(r["event"]["endpoint"]["endpointId"], "light#a");
            assert_eq!(r["event"]["header"]["correlationToken"], "corr");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn control_timeout_and_polling_schedule() {
        let h = harness();
        seed(&h);
        let t0 = Instant::now();
        let r = handle(&h.ctx, ctl("light#a")).await;
        assert_eq!(err_type(&r), "BRIDGE_UNREACHABLE");
        let el = t0.elapsed();
        assert!(
            el >= Duration::from_millis(4000) && el < Duration::from_millis(4200),
            "{el:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn control_early_failures() {
        let h = harness();
        seed(&h);
        assert_eq!(
            err_type(&handle(&h.ctx, ctl("light#zzz")).await),
            "NO_SUCH_ENDPOINT"
        );
        assert!(h.ctx.aws.published.lock().unwrap().is_empty());

        *h.ctx.aws.fail_publish.lock().unwrap() = true;
        assert_eq!(
            err_type(&handle(&h.ctx, ctl("light#a")).await),
            "INTERNAL_ERROR"
        );

        h.clock.store(NOW_MS + 500_000, Ordering::SeqCst);
        assert_eq!(
            err_type(&handle(&h.ctx, ctl("light#a")).await),
            "BRIDGE_UNREACHABLE"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn control_rejects_odd_message_id() {
        let h = harness();
        seed(&h);
        let mut d = ctl("light#a");
        d["directive"]["header"]["messageId"] = json!("a/b#+");
        assert_eq!(err_type(&handle(&h.ctx, d).await), "INVALID_DIRECTIVE");
    }

    fn grant_directive() -> Value {
        let mut d = directive("Alexa.Authorization", "AcceptGrant", None, "x", "m1");
        d["directive"]["payload"] = json!({"grant":{"type":"OAuth2.AuthorizationCode","code":"the-code"},
            "grantee":{"type":"BearerToken","token":"tok1"}});
        d
    }

    #[tokio::test]
    async fn accept_grant_ok() {
        let h = harness();
        seed(&h);
        h.ctx.web.answer(LWA_TOKEN_URL, 200,
            json!({"access_token":"AT","refresh_token":"RT","expires_in":3600,"token_type":"bearer"}));
        let r = handle(&h.ctx, grant_directive()).await;
        assert_eq!(r["event"]["header"]["namespace"], "Alexa.Authorization");
        assert_eq!(r["event"]["header"]["name"], "AcceptGrant.Response");
        let g = h.ctx.aws.get("grant#alice").unwrap();
        assert_eq!(g["refresh_token"], "RT");
        assert_eq!(g["access_token"], "AT");
        assert_eq!(g["expires_at"], NOW_MS / 1000 + 3600);
        let form = &h.ctx.web.calls_to(LWA_TOKEN_URL)[0].1;
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "the-code");
        assert_eq!(form["client_id"], "cid");
        assert_eq!(form["client_secret"], "csecret");
    }

    #[tokio::test]
    async fn accept_grant_failure() {
        let h = harness();
        seed(&h);
        h.ctx
            .web
            .answer(LWA_TOKEN_URL, 400, json!({"error":"invalid_grant"}));
        let r = handle(&h.ctx, grant_directive()).await;
        assert_eq!(err_type(&r), "ACCEPT_GRANT_FAILED");
        assert_eq!(r["event"]["header"]["namespace"], "Alexa.Authorization");
        assert!(h.ctx.aws.get("grant#alice").is_none());
    }
}
