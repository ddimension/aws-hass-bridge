//! Events from the IoT rules (state, discovery) and the reports sent to the Alexa event gateway.

use crate::Error;
use crate::env::{
    Aws, Ctx, DISC_PK, DISC_VERSION_FIELD, DISC_VERSION_PK, LWA_TOKEN_URL, Web, new_message_id,
};
use ahb_protocol::{Discovery, Message, State, VERSION};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use tracing::{debug, info, warn};

/// What an incoming Lambda event is.
#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    Alexa,
    IotState,
    IotDiscovery,
    Unknown,
}

pub fn classify(ev: &Value) -> Kind {
    if ev.get("directive").is_some() {
        return Kind::Alexa;
    }
    if ev.get("v").is_some() {
        match ev["type"].as_str() {
            Some("state") => return Kind::IotState,
            Some("discovery") => return Kind::IotDiscovery,
            _ => {}
        }
    }
    Kind::Unknown
}

/// Handles a state or discovery message from an IoT rule. Errors make Lambda retry.
pub async fn handle_iot<A: Aws, W: Web>(ctx: &Ctx<A, W>, ev: Value) -> Result<(), Error> {
    match serde_json::from_value::<Message>(ev) {
        Ok(Message::State(s)) if s.v == VERSION => on_state(ctx, s).await,
        Ok(Message::Discovery(d)) if d.v == VERSION => on_discovery(ctx, d).await,
        Ok(_) => {
            warn!("unexpected or unsupported message from IoT rule");
            Ok(())
        }
        Err(e) => {
            warn!(reason = %e, "invalid message from IoT rule");
            Ok(())
        }
    }
}

fn with_pk(m: &Message, pk: String) -> Result<Value, Error> {
    let mut v = serde_json::to_value(m).map_err(|e| Error::new(e.to_string()))?;
    v["pk"] = Value::String(pk);
    Ok(v)
}

// ------------------------------------------------------------------ state

fn is_state_report(report: &Value) -> bool {
    report["event"]["header"]["name"] == "StateReport"
}

fn props(report: &Value) -> Vec<Value> {
    if !is_state_report(report) {
        return Vec::new();
    }
    report["context"]["properties"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Identity and value of a property, ignoring `timeOfSample` and `uncertaintyInMilliseconds`.
fn prop_sig(p: &Value) -> (String, String, String, Value) {
    let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
    (s("namespace"), s("name"), s("instance"), p["value"].clone())
}

/// `(changed, unchanged)` properties of `new` compared to `old`; `None` if `new` is no StateReport.
pub fn diff_state(old: &Value, new: &Value) -> Option<(Vec<Value>, Vec<Value>)> {
    if !is_state_report(new) {
        return None;
    }
    let old: Vec<_> = props(old).iter().map(prop_sig).collect();
    let (mut changed, mut same) = (Vec::new(), Vec::new());
    for p in props(new) {
        if old.contains(&prop_sig(&p)) {
            same.push(p);
        } else {
            changed.push(p);
        }
    }
    Some((changed, same))
}

async fn on_state<A: Aws, W: Web>(ctx: &Ctx<A, W>, st: State) -> Result<(), Error> {
    let endpoint_id = st.endpoint_id.clone();
    let report = st.report.clone();
    let item = with_pk(&Message::State(st), format!("state#{endpoint_id}"))?;
    let Some(old) = ctx.aws.put_item(&item).await? else {
        debug!(endpoint_id, "first state, no change report");
        return Ok(());
    };
    let Some((changed, unchanged)) = diff_state(&old["report"], &report) else {
        return Ok(());
    };
    if changed.is_empty() {
        return Ok(());
    }
    let ver = ctx.aws.get_item(DISC_VERSION_PK).await?;
    let disc = ctx
        .disc(ver.as_ref().and_then(|v| v[DISC_VERSION_FIELD].as_str()))
        .await?;
    let callers: Vec<String> = disc
        .as_deref()
        .and_then(|d| d["visibility"][&endpoint_id].as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| c.as_str().map(String::from))
        .collect();
    let grants = load_grants(ctx, &callers).await?;
    for caller in &callers {
        let Some(grant) = grants.get(caller) else {
            continue;
        };
        let token = match access_token(ctx, caller, grant).await {
            Ok(t) => t,
            Err(e) => {
                warn!(caller, reason = %e, "no access token for change report");
                continue;
            }
        };
        let body = change_report(
            &endpoint_id,
            &token,
            &changed,
            &unchanged,
            new_message_id(ctx.now_ms()),
        );
        send_event(ctx, caller, &token, "ChangeReport", &body).await;
    }
    Ok(())
}

pub fn change_report(
    endpoint_id: &str,
    token: &str,
    changed: &[Value],
    unchanged: &[Value],
    message_id: String,
) -> Value {
    json!({
        "context": {"properties": unchanged},
        "event": {
            "header": {"namespace": "Alexa", "name": "ChangeReport",
                "messageId": message_id, "payloadVersion": "3"},
            "endpoint": {"scope": {"type": "BearerToken", "token": token}, "endpointId": endpoint_id},
            "payload": {"change": {"cause": {"type": "PHYSICAL_INTERACTION"}, "properties": changed}}
        }
    })
}

// ------------------------------------------------------------------ grants and gateway

async fn load_grants<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    callers: &[String],
) -> Result<BTreeMap<String, Value>, Error> {
    if callers.is_empty() {
        return Ok(BTreeMap::new());
    }
    let keys: Vec<String> = callers.iter().map(|c| format!("grant#{c}")).collect();
    let items = ctx.aws.batch_get(&keys).await?;
    Ok(callers
        .iter()
        .filter_map(|c| {
            items
                .get(&format!("grant#{c}"))
                .map(|i| (c.clone(), i.clone()))
        })
        .collect())
}

/// Stored access token if it is valid for at least another 60 s, else refreshed via LWA.
async fn access_token<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    caller: &str,
    grant: &Value,
) -> Result<String, Error> {
    let now = ctx.now_s();
    if let (Some(t), Some(exp)) = (grant["access_token"].as_str(), grant["expires_at"].as_u64())
        && !t.is_empty()
        && exp > now + 60
    {
        return Ok(t.to_string());
    }
    let refresh = grant["refresh_token"]
        .as_str()
        .ok_or_else(|| Error::new("grant without refresh token"))?;
    let secrets = ctx.secrets().await?;
    let r = ctx
        .web
        .post_form(
            LWA_TOKEN_URL,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("client_id", &secrets.client_id),
                ("client_secret", &secrets.client_secret),
            ],
        )
        .await?;
    let access = match (r.status, r.body["access_token"].as_str()) {
        (200, Some(a)) => a.to_string(),
        (s, _) => return Err(Error::new(format!("token refresh failed: HTTP {s}"))),
    };
    let mut set = Map::new();
    set.insert("access_token".into(), json!(access));
    set.insert(
        "expires_at".into(),
        json!(now + r.body["expires_in"].as_u64().unwrap_or(3600)),
    );
    if let Some(rt) = r.body["refresh_token"].as_str() {
        set.insert("refresh_token".into(), json!(rt));
    }
    ctx.aws
        .update_item(&format!("grant#{caller}"), &set)
        .await?;
    Ok(access)
}

/// POSTs to the Alexa event gateway; expects 202. Never logs the body (it holds a token).
async fn send_event<A: Aws, W: Web>(
    ctx: &Ctx<A, W>,
    caller: &str,
    token: &str,
    what: &str,
    body: &Value,
) {
    match ctx
        .web
        .post_json(&ctx.cfg.event_gateway_url, token, body)
        .await
    {
        Ok(r) if r.status == 202 => info!(caller, what, "event accepted by Alexa"),
        Ok(r) => {
            // the error body holds no token (only the request does)
            let detail: String = r.body.to_string().chars().take(500).collect();
            warn!(
                caller,
                what,
                status = r.status,
                detail,
                "event gateway did not accept the report"
            )
        }
        Err(e) => warn!(caller, what, reason = %e, "event gateway request failed"),
    }
}

// ------------------------------------------------------------------ discovery

/// Changes for one caller between two discoveries.
#[derive(Debug, Default, PartialEq)]
pub struct CallerPlan {
    pub changed: Vec<Value>,
    pub removed: Vec<String>,
}

fn visible_endpoints<'a>(d: &'a Discovery, caller: &str) -> BTreeMap<String, &'a Value> {
    d.endpoints
        .iter()
        .filter_map(|e| e["endpointId"].as_str().map(|id| (id, e)))
        .filter(|(id, _)| {
            d.visibility
                .get(*id)
                .is_some_and(|l| l.iter().any(|c| c == caller))
        })
        .map(|(id, e)| (id.to_string(), e))
        .collect()
}

pub fn plan_discovery(old: &Discovery, new: &Discovery) -> BTreeMap<String, CallerPlan> {
    let callers: BTreeSet<&String> = old
        .visibility
        .values()
        .chain(new.visibility.values())
        .flatten()
        .collect();
    let mut out = BTreeMap::new();
    for c in callers {
        let (before, now) = (visible_endpoints(old, c), visible_endpoints(new, c));
        let changed: Vec<Value> = now
            .iter()
            .filter(|(id, e)| before.get(*id) != Some(e))
            .map(|(_, e)| (*e).clone())
            .collect();
        let removed: Vec<String> = before
            .keys()
            .filter(|id| !now.contains_key(*id))
            .cloned()
            .collect();
        if !changed.is_empty() || !removed.is_empty() {
            out.insert(c.clone(), CallerPlan { changed, removed });
        }
    }
    out
}

/// Forced re-announce: every endpoint a caller can see goes into its AddOrUpdateReport
/// (removals from the normal diff stay).
pub fn add_reannounce(plan: &mut BTreeMap<String, CallerPlan>, new: &Discovery) {
    let callers: BTreeSet<&String> = new.visibility.values().flatten().collect();
    for c in callers {
        let all: Vec<Value> = visible_endpoints(new, c).into_values().cloned().collect();
        if !all.is_empty() {
            plan.entry(c.clone()).or_default().changed = all;
        }
    }
}

/// Content version of a discovery item: sha256 without the send time (`ts`) and the
/// `reannounce` flag, so the hourly resend of an unchanged discovery is recognised.
fn discovery_version(item: &Value) -> Result<String, Error> {
    let mut v = item.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("ts");
        o.remove("reannounce");
    }
    Ok(hex::encode(Sha256::digest(
        serde_json::to_vec(&v).map_err(|e| Error::new(e.to_string()))?,
    )))
}

/// Endpoints per AddOrUpdateReport: ~2.8 KB each; small batches keep one invalid endpoint
/// from failing the rest and stay far below Alexa's event size limit.
const REPORT_CHUNK: usize = 15;

async fn on_discovery<A: Aws, W: Web>(ctx: &Ctx<A, W>, new: Discovery) -> Result<(), Error> {
    let mut item = with_pk(&Message::Discovery(new.clone()), DISC_PK.into())?;
    let ver = discovery_version(&item)?;
    // unchanged discovery (the bridge resends it hourly): skip the ~130 KB write
    // (not on a forced re-announce, which must reach Alexa)
    let stored = ctx.aws.get_item(DISC_VERSION_PK).await?;
    if !new.reannounce
        && stored.as_ref().and_then(|v| v[DISC_VERSION_FIELD].as_str()) == Some(ver.as_str())
    {
        debug!("discovery unchanged");
        return Ok(());
    }
    item[DISC_VERSION_FIELD] = Value::String(ver.clone());
    let old = ctx.aws.put_item(&item).await?;
    ctx.aws
        .put_item(&json!({"pk": DISC_VERSION_PK, DISC_VERSION_FIELD: ver}))
        .await?;
    let old: Option<Discovery> = match old {
        None => None,
        Some(o) => match serde_json::from_value(o) {
            Ok(o) => Some(o),
            Err(e) => {
                warn!(reason = %e, "previous discovery unreadable");
                None
            }
        },
    };
    let mut plan = match &old {
        Some(o) => plan_discovery(o, &new),
        None if new.reannounce => BTreeMap::new(),
        None => {
            info!(
                endpoints = new.endpoints.len(),
                "first discovery stored, no reports sent"
            );
            return Ok(());
        }
    };
    if new.reannounce {
        add_reannounce(&mut plan, &new);
    }
    info!(
        endpoints = new.endpoints.len(),
        callers_affected = plan.len(),
        reannounce = new.reannounce,
        "discovery stored"
    );
    if plan.is_empty() {
        return Ok(());
    }
    let callers: Vec<String> = plan.keys().cloned().collect();
    let grants = load_grants(ctx, &callers).await?;
    for (caller, p) in &plan {
        let Some(grant) = grants.get(caller) else {
            continue;
        };
        let token = match access_token(ctx, caller, grant).await {
            Ok(t) => t,
            Err(e) => {
                warn!(caller, reason = %e, "no access token for discovery report");
                continue;
            }
        };
        for chunk in p.changed.chunks(REPORT_CHUNK) {
            let body = discovery_report(
                "AddOrUpdateReport",
                &token,
                chunk,
                new_message_id(ctx.now_ms()),
            );
            send_event(ctx, caller, &token, "AddOrUpdateReport", &body).await;
        }
        // one request per endpoint: batched DeleteReports returned HTTP 500
        for id in &p.removed {
            let body = discovery_report(
                "DeleteReport",
                &token,
                &[json!({"endpointId": id})],
                new_message_id(ctx.now_ms()),
            );
            send_event(ctx, caller, &token, "DeleteReport", &body).await;
        }
    }
    Ok(())
}

pub fn discovery_report(name: &str, token: &str, endpoints: &[Value], message_id: String) -> Value {
    json!({"event": {
        "header": {"namespace": "Alexa.Discovery", "name": name,
            "messageId": message_id, "payloadVersion": "3"},
        "payload": {"endpoints": endpoints, "scope": {"type": "BearerToken", "token": token}}}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    fn report(power: &str, bri: u64, ts: &str) -> Value {
        json!({"event":{"header":{"namespace":"Alexa","name":"StateReport","messageId":"m","payloadVersion":"3"},
            "endpoint":{"endpointId":"light#a"},"payload":{}},
            "context":{"properties":[
              {"namespace":"Alexa.PowerController","name":"powerState","value":power,"timeOfSample":ts,"uncertaintyInMilliseconds":0},
              {"namespace":"Alexa.BrightnessController","name":"brightness","value":bri,"timeOfSample":ts,"uncertaintyInMilliseconds":0}]}})
    }

    fn state_msg(report: Value) -> Value {
        json!({"v":1,"type":"state","thing":"home","endpoint_id":"light#a","ts":NOW_MS,"report":report})
    }

    fn grant(h: &Harness, caller: &str, exp: u64) {
        h.ctx.aws.put(json!({"pk":format!("grant#{caller}"),"refresh_token":"RT","access_token":"AT","expires_at":exp}));
    }

    #[test]
    fn classification() {
        assert_eq!(classify(&json!({"directive":{}})), Kind::Alexa);
        assert_eq!(classify(&state_msg(json!({}))), Kind::IotState);
        assert_eq!(
            classify(&json!({"v":1,"type":"discovery"})),
            Kind::IotDiscovery
        );
        assert_eq!(classify(&json!({"v":1,"type":"heartbeat"})), Kind::Unknown);
        assert_eq!(classify(&json!({"type":"state"})), Kind::Unknown);
        assert_eq!(classify(&json!({})), Kind::Unknown);
    }

    #[test]
    fn state_diff() {
        let old = report("ON", 50, "t1");
        // only timestamps differ
        let (c, s) = diff_state(&old, &report("ON", 50, "t2")).unwrap();
        assert!(c.is_empty());
        assert_eq!(s.len(), 2);
        // brightness changed
        let (c, s) = diff_state(&old, &report("ON", 60, "t2")).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0]["name"], "brightness");
        assert_eq!(c[0]["timeOfSample"], "t2");
        assert_eq!(s[0]["name"], "powerState");
        // old was an ErrorResponse: everything is new
        let err = crate::alexa::error_response(1, "ENDPOINT_UNREACHABLE", "x", None, None);
        let (c, s) = diff_state(&err, &old).unwrap();
        assert_eq!((c.len(), s.len()), (2, 0));
        // new is an ErrorResponse: nothing to report
        assert!(diff_state(&old, &err).is_none());
        // instance is part of the identity
        let mut a = json!({"event":{"header":{"name":"StateReport"}},"context":{"properties":[
            {"namespace":"Alexa.ModeController","name":"mode","instance":"x","value":"1"}]}});
        let b = a.clone();
        a["context"]["properties"][0]["instance"] = json!("y");
        assert_eq!(diff_state(&a, &b).unwrap().0.len(), 1);
    }

    #[tokio::test]
    async fn change_report_sent_for_visible_callers_with_grant() {
        let h = harness();
        seed(&h);
        grant(&h, "alice", NOW_MS / 1000 + 600);
        // bob has no grant
        h.ctx.web.answer(GATEWAY, 202, Value::Null);
        h.ctx
            .aws
            .put(json!({"pk":"state#light#a","report":report("ON", 50, "t1")}));
        handle_iot(&h.ctx, state_msg(report("OFF", 50, "t2")))
            .await
            .unwrap();

        let stored = h.ctx.aws.get("state#light#a").unwrap();
        assert_eq!(stored["report"]["context"]["properties"][0]["value"], "OFF");
        assert_eq!(stored["endpoint_id"], "light#a");
        let calls = h.ctx.web.calls_to(GATEWAY);
        assert_eq!(calls.len(), 1);
        let b = &calls[0].1;
        assert_eq!(b["event"]["header"]["name"], "ChangeReport");
        assert_eq!(b["event"]["header"]["namespace"], "Alexa");
        assert_eq!(
            b["event"]["endpoint"]["scope"],
            json!({"type":"BearerToken","token":"AT"})
        );
        assert_eq!(b["event"]["endpoint"]["endpointId"], "light#a");
        assert_eq!(
            b["event"]["payload"]["change"]["cause"]["type"],
            "PHYSICAL_INTERACTION"
        );
        assert_eq!(
            b["event"]["payload"]["change"]["properties"][0]["name"],
            "powerState"
        );
        assert_eq!(b["context"]["properties"][0]["name"], "brightness");
        // access token still valid: no refresh
        assert!(h.ctx.web.calls_to(LWA_TOKEN_URL).is_empty());
    }

    #[tokio::test]
    async fn change_report_refreshes_expiring_token() {
        let h = harness();
        seed(&h);
        grant(&h, "alice", NOW_MS / 1000 + 30);
        h.ctx.web.answer(
            LWA_TOKEN_URL,
            200,
            json!({"access_token":"AT2","expires_in":3600}),
        );
        h.ctx.web.answer(GATEWAY, 202, Value::Null);
        h.ctx
            .aws
            .put(json!({"pk":"state#light#a","report":report("ON", 50, "t1")}));
        handle_iot(&h.ctx, state_msg(report("ON", 70, "t2")))
            .await
            .unwrap();
        let form = &h.ctx.web.calls_to(LWA_TOKEN_URL)[0].1;
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["refresh_token"], "RT");
        let g = h.ctx.aws.get("grant#alice").unwrap();
        assert_eq!(g["access_token"], "AT2");
        assert_eq!(g["expires_at"], NOW_MS / 1000 + 3600);
        assert_eq!(g["refresh_token"], "RT");
        assert_eq!(
            h.ctx.web.calls_to(GATEWAY)[0].1["event"]["endpoint"]["scope"]["token"],
            "AT2"
        );
    }

    #[tokio::test]
    async fn no_change_report_for_first_state_equal_state_or_gateway_errors() {
        let h = harness();
        seed(&h);
        grant(&h, "alice", NOW_MS / 1000 + 600);
        h.ctx.web.answer(GATEWAY, 500, Value::Null);
        // first state ever
        handle_iot(&h.ctx, state_msg(report("ON", 50, "t1")))
            .await
            .unwrap();
        assert!(h.ctx.web.calls_to(GATEWAY).is_empty());
        // only timestamps changed
        handle_iot(&h.ctx, state_msg(report("ON", 50, "t2")))
            .await
            .unwrap();
        assert!(h.ctx.web.calls_to(GATEWAY).is_empty());
        // real change, gateway answers 500: logged, not an error
        handle_iot(&h.ctx, state_msg(report("OFF", 50, "t3")))
            .await
            .unwrap();
        assert_eq!(h.ctx.web.calls_to(GATEWAY).len(), 1);
    }

    fn disc(endpoints: Value, visibility: Value) -> Value {
        json!({"v":1,"type":"discovery","thing":"home","ts":NOW_MS,"hash":"h","endpoints":endpoints,"visibility":visibility})
    }

    #[test]
    fn discovery_plan() {
        let parse = |v: Value| serde_json::from_value::<Discovery>(v).unwrap();
        let old = parse(disc(
            json!([{"endpointId":"a","n":1},{"endpointId":"b","n":1},{"endpointId":"c","n":1}]),
            json!({"a":["alice","bob"],"b":["alice"],"c":["alice"]}),
        ));
        let new = parse(disc(
            json!([{"endpointId":"a","n":1},{"endpointId":"b","n":2},{"endpointId":"d","n":1}]),
            json!({"a":["alice"],"b":["alice"],"d":["alice","bob"]}),
        ));
        let plan = plan_discovery(&old, &new);
        let alice = &plan["alice"];
        assert_eq!(alice.changed.len(), 2); // b changed, d added
        assert_eq!(alice.changed[0]["endpointId"], "b");
        assert_eq!(alice.changed[1]["endpointId"], "d");
        assert_eq!(alice.removed, vec!["c"]);
        let bob = &plan["bob"];
        assert_eq!(bob.changed.len(), 1);
        assert_eq!(bob.changed[0]["endpointId"], "d");
        assert_eq!(bob.removed, vec!["a"]);
        assert!(plan_discovery(&old, &old).is_empty());
    }

    #[tokio::test]
    async fn discovery_reports_added_changed_removed() {
        let h = harness();
        seed(&h); // old disc: light#a (alice, bob), switch#b (alice)
        grant(&h, "alice", NOW_MS / 1000 + 600);
        h.ctx.web.answer(GATEWAY, 202, Value::Null);
        let new = disc(
            json!([{"endpointId":"light#a","friendlyName":"A2"},{"endpointId":"light#c","friendlyName":"C"}]),
            json!({"light#a":["alice","bob"],"light#c":["alice"]}),
        );
        handle_iot(&h.ctx, new).await.unwrap();
        assert_eq!(
            h.ctx.aws.get("disc").unwrap()["endpoints"][1]["endpointId"],
            "light#c"
        );
        let calls = h.ctx.web.calls_to(GATEWAY);
        // one AddOrUpdateReport (bob has no grant) and one DeleteReport per removed endpoint
        assert_eq!(calls.len(), 2);
        let add = &calls[0].1["event"];
        assert_eq!(add["header"]["namespace"], "Alexa.Discovery");
        assert_eq!(add["header"]["name"], "AddOrUpdateReport");
        assert_eq!(add["payload"]["endpoints"].as_array().unwrap().len(), 2);
        assert_eq!(
            add["payload"]["scope"],
            json!({"type":"BearerToken","token":"AT"})
        );
        let del = &calls[1].1["event"];
        assert_eq!(del["header"]["name"], "DeleteReport");
        assert_eq!(
            del["payload"]["endpoints"],
            json!([{"endpointId":"switch#b"}])
        );
    }

    #[test]
    fn reannounce_adds_all_visible_endpoints() {
        let parse = |v: Value| serde_json::from_value::<Discovery>(v).unwrap();
        let d = parse(disc(
            json!([{"endpointId":"a"},{"endpointId":"b"}]),
            json!({"a":["alice","bob"],"b":["alice"]}),
        ));
        let mut plan = plan_discovery(&d, &d);
        assert!(plan.is_empty());
        add_reannounce(&mut plan, &d);
        assert_eq!(plan["alice"].changed.len(), 2);
        assert_eq!(plan["bob"].changed.len(), 1);
        assert!(plan["alice"].removed.is_empty());
    }

    #[test]
    fn discovery_version_ignores_send_time_and_reannounce() {
        let a = disc(json!([{"endpointId":"a"}]), json!({"a":["alice"]}));
        let mut b = a.clone();
        b["ts"] = json!(NOW_MS + 3_600_000);
        b["reannounce"] = json!(true);
        assert_eq!(
            discovery_version(&a).unwrap(),
            discovery_version(&b).unwrap()
        );
        let mut c = a.clone();
        c["endpoints"] = json!([{"endpointId":"a","n":2}]);
        assert_ne!(
            discovery_version(&a).unwrap(),
            discovery_version(&c).unwrap()
        );
    }

    #[tokio::test]
    async fn reannounce_sends_unchanged_discovery_to_alexa() {
        let h = harness();
        seed(&h);
        grant(&h, "alice", NOW_MS / 1000 + 600);
        h.ctx.web.answer(GATEWAY, 202, Value::Null);
        let mut m = disc(
            json!([{"endpointId":"light#a"},{"endpointId":"switch#b"}]),
            json!({"light#a":["alice","bob"],"switch#b":["alice"]}),
        );
        m["reannounce"] = json!(true);
        handle_iot(&h.ctx, m).await.unwrap();
        let calls = h.ctx.web.calls_to(GATEWAY);
        assert_eq!(calls.len(), 1);
        let add = &calls[0].1["event"];
        assert_eq!(add["header"]["name"], "AddOrUpdateReport");
        assert_eq!(add["payload"]["endpoints"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn first_discovery_sends_no_reports() {
        let h = harness();
        grant(&h, "alice", NOW_MS / 1000 + 600);
        h.ctx.web.answer(GATEWAY, 202, Value::Null);
        handle_iot(
            &h.ctx,
            disc(json!([{"endpointId":"a"}]), json!({"a":["alice"]})),
        )
        .await
        .unwrap();
        assert!(h.ctx.aws.get("disc").is_some());
        assert!(h.ctx.web.calls_to(GATEWAY).is_empty());
    }

    #[tokio::test]
    async fn unexpected_messages_are_ignored() {
        let h = harness();
        handle_iot(&h.ctx, json!({"v":2,"type":"state"}))
            .await
            .unwrap();
        handle_iot(&h.ctx, json!({"v":1,"type":"state"}))
            .await
            .unwrap();
        assert!(h.ctx.aws.items.lock().unwrap().is_empty());
    }
}
