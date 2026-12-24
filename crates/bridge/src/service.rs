//! The bridge logic: requests, discovery, state reports, heartbeat.

#[cfg(test)]
use crate::camera::ReqwestWhep;
use crate::camera::{self, Sessions, Whep};
use crate::config::Config;
use crate::debounce::Debouncer;
use crate::exposure::{self, Exposure, Linked, Registry};
use crate::ha_api::{Caller, HaApi};
use crate::ha_http::{HaError, HaHttp, discover_directive, report_state_directive};
use crate::ha_ws::HaEvent;
use crate::mqtt::MqttEvent;
use crate::publisher::Publisher;
use ahb_protocol::{Message, Request, discovery_hash, redact_directive};
use anyhow::{Result, anyhow};
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Semaphore, mpsc};
use tracing::{debug, info, trace, warn};

const MAX_PARALLEL_REQUESTS: usize = 16;
const MAX_PARALLEL_STATE_REPORTS: usize = 4;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `directive.endpoint.endpointId` of an (unwrapped) Alexa directive.
pub fn directive_endpoint(directive: &Value) -> Option<&str> {
    directive.pointer("/endpoint/endpointId")?.as_str()
}

fn header_field<'a>(directive: &'a Value, field: &str) -> &'a str {
    directive
        .pointer(&format!("/header/{field}"))
        .and_then(Value::as_str)
        .unwrap_or("-")
}

/// Milliseconds, rounded up, at least 1 (used when a call happened).
pub fn elapsed_ms(d: std::time::Duration) -> u64 {
    (d.as_micros().div_ceil(1000) as u64).max(1)
}

/// Decides whether a request may be forwarded to HA. `Err` carries the protocol error code.
pub fn gate(
    req: &Request,
    now_ms: u64,
    max_age_s: u64,
    caller_known: bool,
    visibility: &BTreeMap<String, Vec<String>>,
) -> Result<(), &'static str> {
    if now_ms.saturating_sub(req.ts) > max_age_s * 1000 {
        return Err("stale");
    }
    if !caller_known {
        return Err("forbidden");
    }
    if let Some(endpoint) = directive_endpoint(&req.directive) {
        let visible = visibility
            .get(endpoint)
            .is_some_and(|callers| callers.contains(&req.caller));
        if !visible {
            return Err("forbidden");
        }
    }
    Ok(())
}

/// Builds the Response message for the outcome of a request.
pub fn response_message(thing: &str, id: &str, ms: u64, outcome: Result<Value, String>) -> Message {
    match outcome {
        Ok(v) => Message::response_ok(thing, id, ms, v),
        Err(code) => Message::response_err(thing, id, ms, &code),
    }
}

#[derive(Default)]
struct Shared {
    registry: Option<Registry>,
    /// callers assigned in the integration (websocket mode)
    linked: Linked,
    /// endpoint id -> callers, of the current exposure
    visibility: BTreeMap<String, Vec<String>>,
    /// hash and visibility of the last Discovery message that was sent
    last_published: Option<(String, BTreeMap<String, Vec<String>>)>,
    warned_labels: HashSet<String>,
    /// secondary entity id -> primary endpoint id (`cookie.ahb_merged`)
    merged: BTreeMap<String, String>,
    /// HA endpoint id -> camera id attached to it (`camera::add_to_exposure`)
    attached: BTreeMap<String, String>,
}

pub struct Service {
    cfg: Config,
    /// Only for `GET /api/config` (core state).
    ha: HaHttp,
    /// Transport of directives, Discover and ReportState.
    api: Box<dyn HaApi>,
    publisher: Publisher,
    shared: Mutex<Shared>,
    request_slots: Semaphore,
    state_slots: Semaphore,
    discovery_lock: tokio::sync::Mutex<()>,
    whep: Box<dyn Whep>,
    sessions: Sessions,
    /// Connected to AWS IoT (for the status pushed to HA).
    mqtt_up: std::sync::atomic::AtomicBool,
}

impl Service {
    #[cfg(test)]
    pub fn new(cfg: Config, publisher: Publisher) -> Result<Service> {
        Service::with_whep(cfg, publisher, Box::new(ReqwestWhep::new()?))
    }

    #[cfg(test)]
    pub fn with_whep(cfg: Config, publisher: Publisher, whep: Box<dyn Whep>) -> Result<Service> {
        let api = Box::new(HaHttp::new(&cfg.ha.url, cfg.tuning.ha_timeout())?);
        Service::with_api(cfg, publisher, whep, api)
    }

    /// Service with an explicit directive transport (HTTP view or WebSocket command).
    pub fn with_api(
        cfg: Config,
        publisher: Publisher,
        whep: Box<dyn Whep>,
        api: Box<dyn HaApi>,
    ) -> Result<Service> {
        let ha = HaHttp::new(&cfg.ha.url, cfg.tuning.ha_timeout())?;
        Ok(Service {
            cfg,
            ha,
            api,
            publisher,
            shared: Mutex::default(),
            request_slots: Semaphore::new(MAX_PARALLEL_REQUESTS),
            state_slots: Semaphore::new(MAX_PARALLEL_STATE_REPORTS),
            discovery_lock: tokio::sync::Mutex::new(()),
            whep,
            sessions: Sessions::default(),
            mqtt_up: Default::default(),
        })
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The bridge acting for itself (Discover, ReportState).
    fn bridge_caller(&self) -> Caller<'_> {
        Caller {
            name: None,
            token: self.cfg.ha.token.expose(),
            user_id: None,
        }
    }

    pub fn set_registry(&self, registry: Registry) {
        self.shared().registry = Some(registry);
    }

    /// Stores the linked callers; returns whether they changed.
    pub fn set_linked(&self, linked: Linked) -> bool {
        let mut shared = self.shared();
        let changed = shared.linked != linked;
        shared.linked = linked;
        changed
    }

    /// Asks HA for its endpoints and recomputes what is exposed to whom.
    pub async fn refresh(&self) -> Result<Exposure> {
        let registry = self
            .shared()
            .registry
            .clone()
            .ok_or_else(|| anyhow!("HA registries not loaded yet"))?;
        let response = self
            .api
            .directive(self.bridge_caller(), &discover_directive())
            .await?;
        let linked = self.shared().linked.clone();
        let endpoints = response
            .pointer("/event/payload/endpoints")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("HA Discover response has no endpoints"))?;
        let mut exposure = exposure::compute(endpoints, &registry, &self.cfg, &linked);
        let attached = camera::add_to_exposure(&mut exposure, &self.cfg, &linked, &registry);

        let mut shared = self.shared();
        for label in exposure::unknown_labels(&self.cfg, &linked, &registry) {
            if shared.warned_labels.insert(label.clone()) {
                warn!(%label, "label from config does not exist in HA; it matches nothing");
            }
        }
        shared.visibility = exposure.visibility.clone();
        shared.merged = exposure::merged_map(&exposure.endpoints);
        shared.attached = attached;
        Ok(exposure)
    }

    /// Handles one request: checks it, forwards it to HA, logs one INFO line.
    pub async fn handle_request(&self, req: Request) -> Message {
        let mut ms = 0;
        // configured callers win over linked ones
        let configured = self.cfg.callers.get(&req.caller);
        let linked_user = match configured {
            Some(_) => None,
            None => self
                .shared()
                .linked
                .get(&req.caller)
                .map(|l| l.user_id.clone()),
        };
        let known = configured.is_some() || linked_user.is_some();
        let verdict = gate(
            &req,
            now_ms(),
            self.cfg.tuning.request_max_age_s,
            known,
            &self.shared().visibility,
        );
        let outcome = match verdict {
            Err(code) => Err(code.to_string()),
            Ok(()) if known => {
                let start = Instant::now();
                let result = match directive_endpoint(&req.directive) {
                    Some(e)
                        if camera::is_camera_endpoint(e)
                            || (header_field(&req.directive, "namespace") == camera::RTC
                                && self.shared().attached.contains_key(e)) =>
                    {
                        self.handle_camera(&req, e).await
                    }
                    _ => self
                        .api
                        .directive(
                            Caller {
                                name: Some(&req.caller),
                                token: configured.map_or_else(
                                    || self.cfg.ha.token.expose(),
                                    |c| c.token.expose(),
                                ),
                                user_id: linked_user.as_deref(),
                            },
                            &req.directive,
                        )
                        .await
                        .map_err(|e: HaError| {
                            debug!(id = %req.id, "{e}");
                            e.code()
                        }),
                };
                ms = elapsed_ms(start.elapsed());
                result
            }
            Ok(()) => Err("forbidden".to_string()),
        };
        info!(
            id = %req.id,
            caller = %req.caller,
            ns = header_field(&req.directive, "namespace"),
            name = header_field(&req.directive, "name"),
            endpoint = directive_endpoint(&req.directive).unwrap_or("-"),
            result = outcome.as_ref().map_or_else(String::as_str, |_| "ok"),
            ms,
            "request"
        );
        trace!(directive = %redact_directive(serde_json::json!({"directive": req.directive})), "request payload");
        response_message(&self.cfg.thing, &req.id, ms, outcome)
    }

    /// Camera endpoints are answered by the bridge itself; HA is not involved.
    async fn handle_camera(&self, req: &Request, endpoint: &str) -> Result<Value, String> {
        let attached = self.shared().attached.get(endpoint).cloned();
        let cam = self
            .cfg
            .cameras
            .iter()
            .find(|c| {
                (c.endpoint_id() == endpoint || attached.as_deref() == Some(c.id.as_str()))
                    && c.allows(&req.caller)
            })
            .ok_or_else(|| "forbidden".to_string())?;
        camera::handle_directive(cam, &*self.whep, &*self.api, &self.sessions, &req.directive).await
    }

    async fn handle_raw_request(self: Arc<Self>, payload: Vec<u8>) {
        let req = match Message::parse(&payload) {
            Ok(Message::Request(r)) => r,
            Ok(Message::Account(a)) => {
                self.forward_account(a).await;
                return;
            }
            Ok(other) => {
                warn!("ignoring non-request message on request topic: {other:?}");
                return;
            }
            Err(e) => {
                warn!("ignoring unparsable message on request topic: {e}");
                return;
            }
        };
        let Ok(_slot) = self.request_slots.acquire().await else {
            return;
        };
        let response = self.handle_request(req).await;
        self.publisher.publish(&response);
    }

    /// A new Amazon account was linked: tell the integration (repair issue for the HA admin).
    async fn forward_account(&self, a: ahb_protocol::Account) {
        info!(caller = %a.caller, "new Alexa account linked, waiting for assignment in HA");
        let mut account = serde_json::json!({"caller": a.caller});
        if let Some(n) = a.name {
            account["name"] = n.into();
        }
        if let Some(e) = a.email {
            account["email"] = e.into();
        }
        if let Err(e) = self.api.account(&account).await {
            warn!(caller = %a.caller, "cannot forward the account to HA: {e}");
        }
    }

    /// Waits (up to 10 min) until HA reports `RUNNING`. During startup HA's Discover answer is
    /// incomplete; publishing it would make the Lambda send DeleteReports and Alexa would drop
    /// those devices from groups and routines.
    async fn wait_ha_running(&self) -> bool {
        for i in 0..120u32 {
            match self.ha.core_state(self.cfg.ha.token.expose()).await {
                Ok(s) if s == "RUNNING" => return true,
                Ok(s) => {
                    if i == 0 {
                        info!(state = %s, "HA is not running yet, discovery waits");
                    }
                }
                Err(e) => {
                    if i == 0 {
                        warn!("HA state unknown, discovery waits: {e}");
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        false
    }

    async fn discover(&self, force: bool) {
        self.discover_with(force, false).await;
    }

    /// `force`: send the discovery even if unchanged. `reannounce`: additionally the Lambda
    /// sends every visible endpoint to Alexa (AddOrUpdateReport), also if nothing changed.
    async fn discover_with(&self, force: bool, reannounce: bool) {
        let force = force || reannounce;
        let _guard = self.discovery_lock.lock().await;
        if !self.wait_ha_running().await {
            warn!("discovery skipped: HA did not reach RUNNING within 10 min");
            return;
        }
        let exposure = match self.refresh().await {
            Ok(e) => e,
            Err(e) => {
                warn!("discovery failed: {e:#}");
                return;
            }
        };
        let key = (
            discovery_hash(&exposure.endpoints),
            exposure.visibility.clone(),
        );
        let changed = self.shared().last_published.as_ref() != Some(&key);
        info!(endpoints = exposure.endpoints.len(), changed, "discovery");
        if force || changed {
            let build = if reannounce {
                Message::discovery_reannounce
            } else {
                Message::discovery
            };
            let msg = build(
                &self.cfg.thing,
                now_ms(),
                exposure.endpoints,
                exposure.visibility,
            );
            if self.publisher.publish(&msg) {
                self.shared().last_published = Some(key);
            }
        }
        self.publish_all_states().await;
    }

    async fn publish_state(&self, endpoint_id: &str) {
        if camera::is_camera_endpoint(endpoint_id) {
            if self
                .cfg
                .cameras
                .iter()
                .any(|c| c.endpoint_id() == endpoint_id)
            {
                let report = camera::state_report(endpoint_id, now_ms());
                let msg = Message::state(&self.cfg.thing, endpoint_id, now_ms(), report);
                self.publisher.publish(&msg);
            }
            return;
        }
        let Ok(_slot) = self.state_slots.acquire().await else {
            return;
        };
        let directive = report_state_directive(endpoint_id);
        match self.api.directive(self.bridge_caller(), &directive).await {
            Ok(report) => {
                let msg = Message::state(&self.cfg.thing, endpoint_id, now_ms(), report);
                self.publisher.publish(&msg);
            }
            Err(e) => warn!(endpoint = endpoint_id, "ReportState failed: {e}"),
        }
    }

    async fn publish_all_states(&self) {
        let ids: Vec<String> = self.shared().visibility.keys().cloned().collect();
        futures_util::stream::iter(ids)
            .for_each_concurrent(None, |id| async move { self.publish_state(&id).await })
            .await;
    }

    fn publish_heartbeat(&self) {
        let msg = Message::heartbeat(&self.cfg.thing, now_ms(), &crate::version());
        self.publisher.publish(&msg);
    }

    /// Pushes the bridge health to the HA integration (binary sensor "connected to AWS").
    async fn push_status(&self) {
        let status = serde_json::json!({
            "version": crate::version(),
            "aws_connected": self.mqtt_up.load(std::sync::atomic::Ordering::Relaxed),
            "endpoints": self.shared().visibility.len(),
        });
        if let Err(e) = self.api.status(&status).await {
            debug!("status push to HA failed: {e}");
        }
    }

    /// Endpoint to republish for a changed entity (itself, or the primary it is merged into).
    fn state_target(&self, entity_id: &str) -> Option<String> {
        let shared = self.shared();
        exposure::state_target(entity_id, &shared.visibility, &shared.merged)
    }

    /// Main loop. Returns when `shutdown` completes.
    pub async fn run(
        self: Arc<Self>,
        mut ha_events: mpsc::Receiver<HaEvent>,
        mut mqtt_events: mpsc::Receiver<MqttEvent>,
        shutdown: impl Future<Output = ()>,
    ) {
        let tuning = self.cfg.tuning.clone();
        let mut states = Debouncer::new(tuning.state_debounce());
        let mut heartbeat = tokio::time::interval(tuning.heartbeat_interval());
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut hourly = tokio::time::interval_at(
            tokio::time::Instant::now() + tuning.discovery_interval(),
            tuning.discovery_interval(),
        );
        hourly.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tokio::pin!(shutdown);
        let mut last_rediscover: Option<Instant> = None;

        loop {
            let deadline = states.next_deadline();
            tokio::select! {
                () = &mut shutdown => break,
                Some(event) = ha_events.recv() => match event {
                    HaEvent::Registry(registry) => {
                        self.set_registry(registry);
                        let svc = self.clone();
                        tokio::spawn(async move { svc.discover(false).await });
                    }
                    HaEvent::Callers(linked) => {
                        if self.set_linked(linked) {
                            info!("linked callers changed");
                            let svc = self.clone();
                            tokio::spawn(async move { svc.discover(false).await });
                        }
                    }
                    HaEvent::Rediscover => {
                        let now = Instant::now();
                        if rediscover_allowed(last_rediscover, now, REDISCOVER_MIN_GAP) {
                            last_rediscover = Some(now);
                            info!("re-announce requested from HA, forced discovery");
                            let svc = self.clone();
                            tokio::spawn(async move { svc.discover_with(true, true).await });
                        } else {
                            info!("re-announce request ignored (one ran less than 30 s ago)");
                        }
                    }
                    HaEvent::StateChanged(entity) => {
                        if let Some(endpoint) = self.state_target(&entity) {
                            states.push(endpoint, Instant::now());
                        }
                    }
                },
                Some(event) = mqtt_events.recv() => match event {
                    MqttEvent::Connected => {
                        self.mqtt_up.store(true, std::sync::atomic::Ordering::Relaxed);
                        self.publish_heartbeat();
                        let svc = self.clone();
                        tokio::spawn(async move { svc.push_status().await });
                        let svc = self.clone();
                        tokio::spawn(async move { svc.publish_all_states().await });
                    }
                    MqttEvent::Request(payload) => {
                        tokio::spawn(self.clone().handle_raw_request(payload));
                    }
                    MqttEvent::Disconnected => {
                        if self.mqtt_up.swap(false, std::sync::atomic::Ordering::Relaxed) {
                            let svc = self.clone();
                            tokio::spawn(async move { svc.push_status().await });
                        }
                    }
                },
                () = wait_until(deadline) => {
                    for endpoint in states.take_due(Instant::now()) {
                        let svc = self.clone();
                        tokio::spawn(async move { svc.publish_state(&endpoint).await });
                    }
                }
                _ = heartbeat.tick() => {
                    self.publish_heartbeat();
                    let svc = self.clone();
                    tokio::spawn(async move { svc.push_status().await });
                }
                _ = hourly.tick() => {
                    let svc = self.clone();
                    tokio::spawn(async move { svc.discover(true).await });
                }
            }
        }
    }
}

/// Minimum gap between two HA-triggered re-announces.
const REDISCOVER_MIN_GAP: std::time::Duration = std::time::Duration::from_secs(30);

/// Debounce for the HA button: allowed if none ran yet or the last one is at least `gap` ago.
fn rediscover_allowed(last: Option<Instant>, now: Instant, gap: std::time::Duration) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= gap)
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rediscover_debounce() {
        let t0 = Instant::now();
        let gap = std::time::Duration::from_secs(30);
        assert!(rediscover_allowed(None, t0, gap));
        assert!(!rediscover_allowed(
            Some(t0),
            t0 + std::time::Duration::from_secs(29),
            gap
        ));
        assert!(rediscover_allowed(Some(t0), t0 + gap, gap));
    }

    fn req(caller: &str, ts: u64, directive: Value) -> Request {
        Request {
            v: 1,
            id: "m1".into(),
            caller: caller.into(),
            ts,
            directive,
        }
    }

    fn vis() -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([
            (
                "light#a".to_string(),
                vec!["alice".to_string(), "bob".to_string()],
            ),
            ("switch#b".to_string(), vec!["alice".to_string()]),
        ])
    }

    fn directive(endpoint: Option<&str>) -> Value {
        match endpoint {
            Some(e) => json!({"header":{"namespace":"Alexa.PowerController","name":"TurnOn"},
                              "endpoint":{"endpointId":e,"scope":{"token":"bridge"}}}),
            None => json!({"header":{"namespace":"Alexa.Discovery","name":"Discover"}}),
        }
    }

    #[test]
    fn endpoint_extraction() {
        assert_eq!(
            directive_endpoint(&directive(Some("light#a"))),
            Some("light#a")
        );
        assert_eq!(directive_endpoint(&directive(None)), None);
        assert_eq!(
            directive_endpoint(&json!({"endpoint":{"endpointId":5}})),
            None
        );
        assert_eq!(header_field(&directive(None), "name"), "Discover");
        assert_eq!(header_field(&json!({}), "name"), "-");
    }

    #[test]
    fn gate_decisions() {
        let now = 1_000_000;
        let g = |r: Request, known| gate(&r, now, 10, known, &vis());
        let fresh = now - 1000;
        assert_eq!(
            g(req("alice", fresh, directive(Some("light#a"))), true),
            Ok(())
        );
        assert_eq!(
            g(req("alice", fresh, directive(Some("switch#b"))), true),
            Ok(())
        );
        // exactly at the limit is still fine, one ms later is stale
        assert_eq!(g(req("alice", now - 10_000, directive(None)), true), Ok(()));
        assert_eq!(
            g(req("alice", now - 10_001, directive(None)), true),
            Err("stale")
        );
        // stale wins over forbidden
        assert_eq!(
            g(req("x", now - 20_000, directive(None)), false),
            Err("stale")
        );
        assert_eq!(g(req("x", fresh, directive(None)), false), Err("forbidden"));
        // not visible to this caller / unknown endpoint
        assert_eq!(
            g(req("bob", fresh, directive(Some("switch#b"))), true),
            Err("forbidden")
        );
        assert_eq!(
            g(req("alice", fresh, directive(Some("light#zzz"))), true),
            Err("forbidden")
        );
        // no endpoint: forwarded
        assert_eq!(g(req("bob", fresh, directive(None)), true), Ok(()));
        // timestamp in the future is not stale
        assert_eq!(g(req("alice", now + 5000, directive(None)), true), Ok(()));
    }

    #[test]
    fn elapsed_rounds_up() {
        use std::time::Duration;
        assert_eq!(elapsed_ms(Duration::ZERO), 1);
        assert_eq!(elapsed_ms(Duration::from_micros(1)), 1);
        assert_eq!(elapsed_ms(Duration::from_micros(1001)), 2);
        assert_eq!(elapsed_ms(Duration::from_millis(31)), 31);
    }

    #[test]
    fn response_mapping() {
        let ok = response_message("t", "m1", 5, Ok(json!({"event":{}})));
        assert_eq!(ok, Message::response_ok("t", "m1", 5, json!({"event":{}})));
        let err = response_message("t", "m1", 5, Err(HaError::Status(502).code()));
        assert_eq!(err, Message::response_err("t", "m1", 5, "ha_http_502"));
        let err = response_message("t", "m1", 5, Err(HaError::Unreachable("x".into()).code()));
        assert_eq!(err, Message::response_err("t", "m1", 5, "ha_unreachable"));
    }

    type Seen = Arc<Mutex<Vec<(Option<String>, Value)>>>;

    /// Fake transport that records who asked and answers with a canned event.
    struct FakeApi {
        seen: Seen,
        fail: Option<HaError>,
        /// accounts forwarded to HA, and the user ids directives ran as
        accounts: Arc<Mutex<Vec<Value>>>,
        users: Arc<Mutex<Vec<Option<String>>>>,
    }

    impl HaApi for FakeApi {
        fn directive<'a>(
            &'a self,
            who: Caller<'a>,
            directive: &'a Value,
        ) -> camera::BoxFut<'a, Result<Value, HaError>> {
            self.users
                .lock()
                .unwrap()
                .push(who.user_id.map(str::to_string));
            self.seen
                .lock()
                .unwrap()
                .push((who.name.map(str::to_string), directive.clone()));
            let out = match &self.fail {
                None => Ok(json!({"event": {"header": {"name": "Response"}}})),
                Some(HaError::Ws(m)) => Err(HaError::Ws(m.clone())),
                Some(_) => Err(HaError::Unreachable("down".into())),
            };
            Box::pin(async move { out })
        }

        fn account<'a>(&'a self, account: &'a Value) -> camera::BoxFut<'a, Result<(), HaError>> {
            self.accounts.lock().unwrap().push(account.clone());
            Box::pin(async { Ok(()) })
        }
    }

    fn fake_service(fail: Option<HaError>) -> (Service, Seen) {
        let seen = Seen::default();
        let svc = Service::with_api(
            test_cfg(),
            Publisher::Memory(Arc::new(Mutex::new(Vec::new())), "t".into()),
            Box::new(camera::fake::FakeWhep::default()),
            Box::new(FakeApi {
                seen: seen.clone(),
                fail,
                accounts: Default::default(),
                users: Default::default(),
            }),
        )
        .unwrap();
        svc.shared().visibility = vis();
        (svc, seen)
    }

    #[tokio::test]
    async fn request_routes_through_the_transport_with_caller_name() {
        let (svc, seen) = fake_service(None);
        let r = svc
            .handle_request(req("alice", now_ms(), directive(Some("light#a"))))
            .await;
        let Message::Response(r) = r else { panic!() };
        assert!(r.ok);
        assert_eq!(r.response.unwrap()["event"]["header"]["name"], "Response");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.as_deref(), Some("alice"));
        assert_eq!(seen[0].1["endpoint"]["endpointId"], "light#a");
    }

    #[tokio::test]
    async fn transport_errors_become_protocol_codes() {
        for (fail, code) in [
            (
                HaError::Ws("not_found: unknown user_id".into()),
                "ha_ws_error",
            ),
            (HaError::Unreachable("x".into()), "ha_unreachable"),
        ] {
            let (svc, _) = fake_service(Some(fail));
            let r = svc
                .handle_request(req("alice", now_ms(), directive(Some("light#a"))))
                .await;
            assert!(
                matches!(r, Message::Response(ref x) if !x.ok && x.error.as_deref() == Some(code))
            );
        }
    }

    #[tokio::test]
    async fn refresh_and_report_state_use_the_bridge_caller() {
        let (svc, seen) = fake_service(None);
        svc.set_registry(Registry::default());
        // the canned answer has no endpoints: refresh fails, but only after asking as the bridge
        assert!(svc.refresh().await.is_err());
        svc.publish_state("light#a").await;
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|(who, _)| who.is_none()));
        assert_eq!(seen[0].1["header"]["name"], "Discover");
        assert_eq!(seen[1].1["header"]["name"], "ReportState");
    }

    fn test_cfg() -> Config {
        Config::parse(
            "thing = \"t\"\n[ha]\nurl = \"http://127.0.0.1:1\"\ntoken_file = \"x\"\n[callers.alice]\ntoken_file = \"a\"\n",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn handle_request_rejections_never_call_ha() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let svc = Service::new(test_cfg(), Publisher::Memory(sink, "t".into())).unwrap();
        svc.shared().visibility = vis();
        let r = svc
            .handle_request(req("alice", now_ms() - 60_000, directive(None)))
            .await;
        assert!(matches!(r, Message::Response(ref x) if x.error.as_deref() == Some("stale")));
        let r = svc
            .handle_request(req("mallory", now_ms(), directive(None)))
            .await;
        assert!(matches!(r, Message::Response(ref x) if x.error.as_deref() == Some("forbidden")));
        let r = svc
            .handle_request(req("alice", now_ms(), directive(Some("switch#nope"))))
            .await;
        assert!(
            matches!(r, Message::Response(ref x) if !x.ok && x.error.as_deref() == Some("forbidden"))
        );
    }

    #[tokio::test]
    async fn account_message_is_forwarded_and_linked_callers_run_as_their_user() {
        let accounts = Arc::new(Mutex::new(Vec::new()));
        let users = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::new(Mutex::new(Vec::new()));
        let svc = Arc::new(
            Service::with_api(
                test_cfg(),
                Publisher::Memory(sink.clone(), "t".into()),
                Box::new(camera::fake::FakeWhep::default()),
                Box::new(FakeApi {
                    seen: Seen::default(),
                    fail: None,
                    accounts: accounts.clone(),
                    users: users.clone(),
                }),
            )
            .unwrap(),
        );
        let acct = |name: Option<&str>, email: Option<&str>| {
            Message::Account(ahb_protocol::Account {
                v: 1,
                caller: "acct-1".into(),
                name: name.map(Into::into),
                email: email.map(Into::into),
                ts: now_ms(),
            })
            .to_bytes()
            .unwrap()
        };
        svc.clone()
            .handle_raw_request(acct(Some("Bob"), None))
            .await;
        svc.clone().handle_raw_request(acct(None, None)).await;
        assert_eq!(
            *accounts.lock().unwrap(),
            [
                json!({"caller": "acct-1", "name": "Bob"}),
                json!({"caller": "acct-1"})
            ]
        );
        assert!(
            sink.lock().unwrap().is_empty(),
            "no response for an account"
        );

        // unknown caller: forbidden; after linking: allowed, runs as the linked HA user
        svc.shared().visibility = BTreeMap::from([("light#a".into(), vec!["acct-1".into()])]);
        let r = svc
            .handle_request(req("acct-1", now_ms(), directive(Some("light#a"))))
            .await;
        assert!(matches!(r, Message::Response(ref x) if x.error.as_deref() == Some("forbidden")));
        assert!(svc.set_linked(Linked::from([(
            "acct-1".to_string(),
            exposure::LinkedCaller {
                user_id: "u1".into(),
                ..Default::default()
            }
        )])));
        let same = svc.shared().linked.clone();
        assert!(!svc.set_linked(same));
        let r = svc
            .handle_request(req("acct-1", now_ms(), directive(Some("light#a"))))
            .await;
        assert!(matches!(r, Message::Response(ref x) if x.ok));
        assert_eq!(*users.lock().unwrap(), [Some("u1".to_string())]);
    }

    #[tokio::test]
    async fn unreachable_ha_maps_to_error_and_publishes() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let svc = Arc::new(
            Service::new(test_cfg(), Publisher::Memory(sink.clone(), "t".into())).unwrap(),
        );
        svc.shared().visibility = vis();
        let payload = Message::request("m9", "alice", now_ms(), directive(Some("light#a")))
            .to_bytes()
            .unwrap();
        svc.clone().handle_raw_request(payload).await;
        let sent = sink.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "$aws/rules/ahb_t_resp");
        assert!(
            matches!(&sent[0].1, Message::Response(r) if r.id == "m9" && r.error.as_deref() == Some("ha_unreachable"))
        );
    }

    fn cam_cfg() -> Config {
        Config::parse(
            "thing = \"t\"\n[ha]\nurl = \"http://127.0.0.1:1\"\ntoken_file = \"x\"\n[callers.alice]\n[callers.bob]\n\
             [[cameras]]\nid = \"gardencam\"\nname = \"Gardencam\"\nwhep = \"http://cam/s/whep\"\ncallers = [\"alice\"]\n",
        )
        .unwrap()
    }

    fn cam_service(fail: bool) -> (Service, Arc<camera::fake::FakeWhep>) {
        struct Shim(Arc<camera::fake::FakeWhep>);
        impl Whep for Shim {
            fn offer<'a>(
                &'a self,
                url: &'a str,
                auth: Option<&'a str>,
                sdp: String,
            ) -> camera::BoxFut<'a, Result<camera::WhepAnswer, String>> {
                self.0.offer(url, auth, sdp)
            }
            fn delete<'a>(
                &'a self,
                url: &'a str,
                auth: Option<&'a str>,
            ) -> camera::BoxFut<'a, Result<(), String>> {
                self.0.delete(url, auth)
            }
        }
        let fake = Arc::new(camera::fake::FakeWhep {
            fail,
            ..Default::default()
        });
        let sink = Arc::new(Mutex::new(Vec::new()));
        let cfg = cam_cfg();
        let svc = Service::with_whep(
            cfg,
            Publisher::Memory(sink, "t".into()),
            Box::new(Shim(fake.clone())),
        )
        .unwrap();
        let mut ex = exposure::Exposure::default();
        camera::add_to_exposure(&mut ex, &svc.cfg, &Default::default(), &Default::default());
        svc.shared().visibility = ex.visibility;
        (svc, fake)
    }

    fn rtc(caller: &str, endpoint: &str, name: &str, payload: Value) -> Request {
        req(
            caller,
            now_ms(),
            json!({"header":{"namespace":camera::RTC,"name":name,"messageId":"m","correlationToken":"ct"},
                   "endpoint":{"endpointId":endpoint,"scope":{"token":"bridge"}},"payload":payload}),
        )
    }

    #[tokio::test]
    async fn camera_session_flow_without_ha() {
        let (svc, fake) = cam_service(false);
        let offer = json!({"sessionId":"s1","offer":{"format":"SDP","value":"v=0"}});
        let r = svc
            .handle_request(rtc(
                "alice",
                "camera#gardencam",
                "InitiateSessionWithOffer",
                offer,
            ))
            .await;
        let Message::Response(r) = r else { panic!() };
        assert!(r.ok, "{:?}", r.error);
        let ev = r.response.unwrap();
        assert_eq!(ev["event"]["header"]["name"], "AnswerGeneratedForSession");
        assert_eq!(ev["event"]["header"]["correlationToken"], "ct");
        let r = svc
            .handle_request(rtc(
                "alice",
                "camera#gardencam",
                "SessionConnected",
                json!({"sessionId":"s1"}),
            ))
            .await;
        assert!(matches!(r, Message::Response(ref x) if x.ok));
        svc.handle_request(rtc(
            "alice",
            "camera#gardencam",
            "SessionDisconnected",
            json!({"sessionId":"s1"}),
        ))
        .await;
        assert_eq!(fake.deletes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn camera_errors() {
        let (svc, _) = cam_service(true);
        let code = |m: Message| match m {
            Message::Response(r) => r.error.unwrap_or_default(),
            _ => String::new(),
        };
        let offer = json!({"sessionId":"s1","offer":{"format":"SDP","value":"v=0"}});
        assert_eq!(
            code(
                svc.handle_request(rtc(
                    "alice",
                    "camera#gardencam",
                    "InitiateSessionWithOffer",
                    offer.clone()
                ))
                .await
            ),
            "endpoint_unreachable"
        );
        // caller not allowed, unknown camera
        assert_eq!(
            code(
                svc.handle_request(rtc(
                    "bob",
                    "camera#gardencam",
                    "InitiateSessionWithOffer",
                    offer.clone()
                ))
                .await
            ),
            "forbidden"
        );
        assert_eq!(
            code(
                svc.handle_request(rtc(
                    "alice",
                    "camera#nope",
                    "InitiateSessionWithOffer",
                    offer
                ))
                .await
            ),
            "forbidden"
        );
        // other namespace on a camera
        let mut r = rtc("alice", "camera#gardencam", "TurnOn", json!({}));
        r.directive["header"]["namespace"] = json!("Alexa.PowerController");
        assert_eq!(code(svc.handle_request(r).await), "invalid_directive");
    }

    #[tokio::test]
    async fn camera_state_is_published_without_ha() {
        let (svc, _) = cam_service(false);
        let sink = Arc::new(Mutex::new(Vec::new()));
        let svc = Service {
            publisher: Publisher::Memory(sink.clone(), "t".into()),
            ..svc
        };
        svc.publish_all_states().await;
        let sent = sink.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "$aws/rules/ahb_t_state");
        assert!(
            matches!(&sent[0].1, Message::State(s) if s.endpoint_id == "camera#gardencam"
            && s.report["context"]["properties"][0]["name"] == "connectivity")
        );
    }
}
