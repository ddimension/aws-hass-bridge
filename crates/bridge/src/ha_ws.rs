//! HA WebSocket API: label/entity registries and change events.

use crate::camera::BoxFut;
use crate::exposure::{Linked, Registry, parse_linked};
use crate::ha_api::{Caller, HaApi};
use crate::ha_http::HaError;
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{debug, info, warn};

const CALL_TIMEOUT: Duration = Duration::from_secs(15);
const PING_EVERY: Duration = Duration::from_secs(30);
const IDLE_LIMIT: Duration = Duration::from_secs(90);
/// Queue of WebSocket commands waiting for the session task (`websocket` mode).
const COMMAND_QUEUE: usize = 64;
/// Per caller, resolving its HA user id must not take longer than this.
const USER_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Fired by the integration when an account was assigned or revoked.
const EVENT_CALLERS_UPDATED: &str = "aws_hass_bridge_callers_updated";
/// Fired by the integration's button "An Alexa neu melden" (optional, integration 0.9.0+).
pub const EVENT_REDISCOVER: &str = "aws_hass_bridge_rediscover";
const EVENT_TYPES: [&str; 5] = [
    "state_changed",
    "entity_registry_updated",
    "label_registry_updated",
    EVENT_CALLERS_UPDATED,
    EVENT_REDISCOVER,
];

/// What the service learns from HA.
pub enum HaEvent {
    /// Fresh registries (after every (re)connect and after registry changes).
    Registry(Registry),
    /// Callers assigned in the integration (websocket mode only), after connect and on change.
    Callers(Linked),
    /// `state_changed` for this entity id.
    StateChanged(String),
    /// Button in HA: run a forced discovery that re-announces every endpoint to Alexa.
    Rediscover,
}

/// `http(s)://host:port[/]` -> `ws(s)://host:port/api/websocket`
pub fn websocket_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let rest = base
        .strip_prefix("https://")
        .map(|r| format!("wss://{r}"))
        .or_else(|| base.strip_prefix("http://").map(|r| format!("ws://{r}")))
        .unwrap_or_else(|| base.to_string());
    format!("{rest}/api/websocket")
}

pub struct Conn {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    /// Events received while waiting for a command result.
    pending: VecDeque<Value>,
}

impl Conn {
    pub async fn open(url: &str, token: &str) -> Result<Conn> {
        let (ws, _) = timeout(CALL_TIMEOUT, connect_async(url))
            .await
            .context("connect timed out")?
            .context("connect failed")?;
        let mut c = Conn {
            ws,
            next_id: 1,
            pending: VecDeque::new(),
        };
        let hello = c.recv().await?;
        if hello["type"] != "auth_required" {
            bail!("unexpected greeting: {}", hello["type"]);
        }
        c.send(json!({"type": "auth", "access_token": token}))
            .await?;
        match c.recv().await?["type"].as_str() {
            Some("auth_ok") => Ok(c),
            other => bail!("authentication failed ({})", other.unwrap_or("?")),
        }
    }

    async fn send(&mut self, v: Value) -> Result<()> {
        self.ws.send(Message::text(v.to_string())).await?;
        Ok(())
    }

    /// Next JSON text frame (cancel safe).
    async fn recv(&mut self) -> Result<Value> {
        loop {
            match self
                .ws
                .next()
                .await
                .ok_or_else(|| anyhow!("connection closed"))??
            {
                Message::Text(t) => return Ok(serde_json::from_str(t.as_str())?),
                Message::Close(_) => bail!("closed by HA"),
                _ => {}
            }
        }
    }

    /// Sends a command and waits for its result. Other messages are queued as events.
    pub async fn call(&mut self, mut cmd: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        cmd["id"] = id.into();
        self.send(cmd).await?;
        timeout(CALL_TIMEOUT, async {
            loop {
                let msg = self.recv().await?;
                if msg["id"] != id || msg["type"] != "result" {
                    self.pending.push_back(msg);
                } else if msg["success"] == true {
                    return Ok(msg["result"].clone());
                } else {
                    bail!("command failed: {}", msg["error"]["message"]);
                }
            }
        })
        .await
        .context("command timed out")?
    }

    pub async fn load_registry(&mut self) -> Result<Registry> {
        let labels = self
            .call(json!({"type": "config/label_registry/list"}))
            .await?;
        let entities = self
            .call(json!({"type": "config/entity_registry/list"}))
            .await?;
        Ok(Registry::from_ha(&labels, &entities))
    }

    /// Linked callers of the integration. A failing command (integration too old) means none.
    /// Linked callers assigned in HA; `Err` while the integration is not (yet) loaded.
    pub async fn load_callers(&mut self) -> Result<Linked> {
        let v = self.call(json!({"type": CMD_CALLERS})).await?;
        Ok(parse_linked(&v))
    }

    /// Initial load: HA may accept connections before the integration is set up (answer `not_loaded`).
    /// Retry for up to `CALLERS_WAIT` so the first discovery does not withdraw every linked caller's
    /// devices; afterwards `None`: keep the callers known so far (none on the first start; the
    /// integration fires `callers_updated` once loaded).
    async fn initial_callers(&mut self) -> Option<Linked> {
        let until = Instant::now() + CALLERS_WAIT;
        loop {
            match self.load_callers().await {
                Ok(l) => return Some(l),
                Err(e) if Instant::now() < until => {
                    debug!("aws_hass_bridge/callers not available yet: {e:#}");
                    tokio::time::sleep(CALLERS_RETRY).await;
                }
                Err(e) => {
                    warn!(
                        "aws_hass_bridge/callers not available, keeping the known callers: {e:#}"
                    );
                    return None;
                }
            }
        }
    }
}

const CALLERS_WAIT: Duration = Duration::from_secs(120);
const CALLERS_RETRY: Duration = Duration::from_secs(5);

/// WebSocket command of the `aws_hass_bridge` integration (ha-integration/).
pub const CMD_DIRECTIVE: &str = "aws_hass_bridge/directive";
pub const CMD_INFO: &str = "aws_hass_bridge/info";
/// Bridge health pushed to the integration on every heartbeat.
pub const CMD_CAMERA_OFFER: &str = "aws_hass_bridge/camera_offer";
pub const CMD_CAMERA_CLOSE: &str = "aws_hass_bridge/camera_close";
pub const CMD_STATUS: &str = "aws_hass_bridge/status";
/// A newly linked Amazon account, waiting for assignment in HA.
pub const CMD_ACCOUNT: &str = "aws_hass_bridge/account";
/// Callers assigned to HA users.
pub const CMD_CALLERS: &str = "aws_hass_bridge/callers";

type Reply = oneshot::Sender<Result<Value, HaError>>;

struct Cmd {
    /// Command without `id` (the session assigns it).
    payload: Value,
    reply: Reply,
}

#[derive(Default)]
struct LinkState {
    connected: AtomicBool,
    /// caller name -> HA user id
    users: Mutex<BTreeMap<String, String>>,
}

/// Client side of the request channel: `HaApi` over the session's WebSocket connection.
/// Safe to use from many tasks; every call has its own oneshot reply.
pub struct WsApi {
    tx: mpsc::Sender<Cmd>,
    state: Arc<LinkState>,
    timeout: Duration,
}

/// Session side of the request channel, handed to [`run`].
pub struct WsLink {
    rx: mpsc::Receiver<Cmd>,
    state: Arc<LinkState>,
    /// (caller name, own token) of callers that have their own token
    callers: Vec<(String, String)>,
}

pub fn api_channel(timeout: Duration, callers: Vec<(String, String)>) -> (WsApi, WsLink) {
    let (tx, rx) = mpsc::channel(COMMAND_QUEUE);
    let state = Arc::new(LinkState::default());
    (
        WsApi {
            tx,
            state: state.clone(),
            timeout,
        },
        WsLink { rx, state, callers },
    )
}

/// `aws_hass_bridge/directive` command for a directive; `user_id` attributes it to a person.
pub fn directive_command(directive: &Value, user_id: Option<&str>) -> Value {
    let mut cmd = json!({"type": CMD_DIRECTIVE, "directive": directive});
    if let Some(u) = user_id {
        cmd["user_id"] = u.into();
    }
    cmd
}

/// Result message of HA -> value or error (`success: false` becomes `HaError::Ws`).
pub fn result_of(msg: &Value) -> Result<Value, HaError> {
    if msg["success"] == true {
        return Ok(msg["result"].clone());
    }
    let code = msg["error"]["code"].as_str().unwrap_or("unknown");
    let text = msg["error"]["message"].as_str().unwrap_or("");
    Err(HaError::Ws(format!("{code}: {text}")))
}

/// Hands a `result` message to the waiting caller. Returns whether somebody was waiting.
fn deliver(pending: &mut HashMap<u64, Reply>, msg: &Value) -> bool {
    let Some(reply) = msg["id"].as_u64().and_then(|id| pending.remove(&id)) else {
        return false;
    };
    let _ = reply.send(result_of(msg));
    true
}

impl WsApi {
    /// Sends one command and waits for its result (timeout = `tuning.ha_timeout_ms`).
    /// Not connected, queue full, timeout and a lost connection are `Unreachable`;
    /// an error result from HA is `Ws`.
    pub async fn call(&self, payload: Value) -> Result<Value, HaError> {
        self.call_within(payload, self.timeout).await
    }

    /// Like [`call`](Self::call) with an explicit timeout.
    pub async fn call_within(&self, payload: Value, timeout: Duration) -> Result<Value, HaError> {
        let unreachable = |why: &str| HaError::Unreachable(format!("HA WebSocket {why}"));
        if !self.state.connected.load(Ordering::Acquire) {
            return Err(unreachable("is not connected"));
        }
        let (reply, rx) = oneshot::channel();
        self.tx
            .try_send(Cmd { payload, reply })
            .map_err(|_| unreachable("command queue is full"))?;
        match tokio::time::timeout(timeout, rx).await {
            Err(_) => Err(unreachable("did not answer in time")),
            Ok(Err(_)) => Err(unreachable("connection was lost")),
            Ok(Ok(result)) => result,
        }
    }

    fn user_id(&self, caller: Option<&str>) -> Option<String> {
        let users = self
            .state
            .users
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        users.get(caller?).cloned()
    }
}

impl HaApi for WsApi {
    fn directive<'a>(
        &'a self,
        who: Caller<'a>,
        directive: &'a Value,
    ) -> BoxFut<'a, Result<Value, HaError>> {
        Box::pin(async move {
            let user = who
                .user_id
                .map(String::from)
                .or_else(|| self.user_id(who.name));
            self.call(directive_command(directive, user.as_deref()))
                .await
        })
    }

    fn command<'a>(
        &'a self,
        payload: Value,
        timeout: Duration,
    ) -> BoxFut<'a, Result<Value, HaError>> {
        Box::pin(async move { self.call_within(payload, timeout).await })
    }

    fn status<'a>(&'a self, status: &'a Value) -> BoxFut<'a, Result<(), HaError>> {
        Box::pin(async move {
            // one `status` object: unknown fields stay compatible with older integrations
            self.call(json!({"type": CMD_STATUS, "status": status}))
                .await
                .map(|_| ())
        })
    }

    fn account<'a>(&'a self, account: &'a Value) -> BoxFut<'a, Result<(), HaError>> {
        Box::pin(async move {
            self.call(json!({"type": CMD_ACCOUNT, "account": account}))
                .await
                .map(|_| ())
        })
    }
}

impl WsLink {
    /// Resolves the HA user id of every caller with an own token (short WS auth +
    /// `auth/current_user`). A failure is logged; that caller then runs as the bridge user.
    async fn refresh_users(&self, url: &str) {
        let mut users = BTreeMap::new();
        for (name, token) in &self.callers {
            match timeout(USER_LOOKUP_TIMEOUT, current_user_id(url, token)).await {
                Ok(Ok(id)) => {
                    users.insert(name.clone(), id);
                }
                Ok(Err(e)) => {
                    warn!(caller = %name, "cannot resolve HA user, runs as bridge user: {e:#}")
                }
                Err(_) => warn!(caller = %name, "resolving HA user timed out, runs as bridge user"),
            }
        }
        debug!(resolved = users.len(), "HA users of callers");
        *self
            .state
            .users
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = users;
    }
}

/// HA user id behind a token (WS `auth/current_user`).
pub async fn current_user_id(url: &str, token: &str) -> Result<String> {
    let user = Conn::open(url, token)
        .await?
        .call(json!({"type": "auth/current_user"}))
        .await?;
    user["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("auth/current_user returned no id"))
}

/// Connects once and loads the registries (for `request` mode).
pub async fn fetch_registry(ws_url: &str, token: &str) -> Result<Registry> {
    Conn::open(ws_url, token).await?.load_registry().await
}

/// Keeps a session to HA alive until the receiver is dropped. Reconnects with backoff.
///
/// With `link` (`websocket` API mode) the session also executes the commands of the
/// matching [`WsApi`] and re-resolves the callers' HA user ids after every (re)connect.
pub async fn run(
    ws_url: String,
    token: String,
    registry_debounce: Duration,
    tx: mpsc::Sender<HaEvent>,
    mut link: Option<WsLink>,
) {
    let url = ws_url;
    let mut backoff = Duration::from_secs(1);
    while !tx.is_closed() {
        let outcome = session(
            &url,
            &token,
            registry_debounce,
            &tx,
            &mut backoff,
            &mut link,
        )
        .await;
        if let Some(l) = &link {
            l.state.connected.store(false, Ordering::Release);
        }
        match outcome {
            Ok(()) => return,
            Err(e) => warn!("HA WebSocket: {e:#}; reconnecting in {backoff:?}"),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

/// One connection. `Ok(())` means the receiver is gone.
async fn session(
    url: &str,
    token: &str,
    registry_debounce: Duration,
    tx: &mpsc::Sender<HaEvent>,
    backoff: &mut Duration,
    link: &mut Option<WsLink>,
) -> Result<()> {
    let mut c = Conn::open(url, token).await?;
    for event_type in EVENT_TYPES {
        c.call(json!({"type": "subscribe_events", "event_type": event_type}))
            .await?;
    }
    let registry = c.load_registry().await?;
    info!(
        labels = registry.labels.len(),
        labelled_entities = registry.entity_labels.len(),
        "HA WebSocket connected"
    );
    *backoff = Duration::from_secs(1);
    if let Some(l) = link.as_mut() {
        l.refresh_users(url).await;
        // commands queued while we were away are stale: their callers have timed out
        while l.rx.try_recv().is_ok() {}
        l.state.connected.store(true, Ordering::Release);
    }
    let ws_mode = link.is_some();
    // callers first: the registry event starts a discovery, which must already know them
    if ws_mode
        && let Some(linked) = c.initial_callers().await
        && tx.send(HaEvent::Callers(linked)).await.is_err()
    {
        return Ok(());
    }
    if tx.send(HaEvent::Registry(registry)).await.is_err() {
        return Ok(());
    }
    let mut pending: HashMap<u64, Reply> = HashMap::new();

    let mut reload_at: Option<Instant> = None;
    let mut ping = tokio::time::interval(PING_EVERY);
    let mut last_rx = Instant::now();
    loop {
        let msg = match c.pending.pop_front() {
            Some(m) => m,
            None => tokio::select! {
                m = c.recv() => { last_rx = Instant::now(); m? }
                _ = async { match reload_at {
                    Some(t) => sleep_until(t).await,
                    None => std::future::pending().await,
                } } => {
                    reload_at = None;
                    let registry = c.load_registry().await?;
                    if tx.send(HaEvent::Registry(registry)).await.is_err() {
                        return Ok(());
                    }
                    continue;
                }
                cmd = async { match link.as_mut() {
                    Some(l) => l.rx.recv().await,
                    None => std::future::pending().await,
                } } => {
                    let Some(Cmd { mut payload, reply }) = cmd else {
                        *link = None; // all WsApi handles are gone
                        continue;
                    };
                    if reply.is_closed() {
                        continue; // the caller gave up already
                    }
                    let id = c.next_id;
                    c.next_id += 1;
                    payload["id"] = id.into();
                    if let Err(e) = c.send(payload).await {
                        let _ = reply.send(Err(HaError::Unreachable(e.to_string())));
                        return Err(e);
                    }
                    pending.insert(id, reply);
                    continue;
                }
                _ = ping.tick() => {
                    if last_rx.elapsed() > IDLE_LIMIT {
                        bail!("no data from HA for {IDLE_LIMIT:?}");
                    }
                    pending.retain(|_, r| !r.is_closed());
                    let id = c.next_id;
                    c.next_id += 1;
                    c.send(json!({"id": id, "type": "ping"})).await?;
                    continue;
                }
            },
        };
        if msg["type"] == "result" {
            deliver(&mut pending, &msg);
            continue;
        }
        if msg["type"] != "event" {
            continue; // pong
        }
        let event = &msg["event"];
        match event["event_type"].as_str() {
            Some("state_changed") => {
                if let Some(entity) = event["data"]["entity_id"].as_str()
                    && tx.send(HaEvent::StateChanged(entity.into())).await.is_err()
                {
                    return Ok(());
                }
            }
            Some(EVENT_REDISCOVER) => {
                if tx.send(HaEvent::Rediscover).await.is_err() {
                    return Ok(());
                }
            }
            Some(EVENT_CALLERS_UPDATED) if ws_mode => {
                // also fired when the integration options (exposure) change: rediscover
                reload_at = Some(Instant::now() + registry_debounce);
                match c.load_callers().await {
                    Ok(linked) => {
                        if tx.send(HaEvent::Callers(linked)).await.is_err() {
                            return Ok(());
                        }
                    }
                    // keep the previous set: a transient error must not withdraw devices
                    Err(e) => {
                        warn!("aws_hass_bridge/callers failed, keeping the previous callers: {e:#}")
                    }
                }
            }
            Some("entity_registry_updated" | "label_registry_updated") => {
                debug!("registry change, reload scheduled");
                reload_at = Some(Instant::now() + registry_debounce);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscribes_to_rediscover_event() {
        assert!(EVENT_TYPES.contains(&"aws_hass_bridge_rediscover"));
        assert!(EVENT_TYPES.contains(&EVENT_CALLERS_UPDATED));
    }

    #[test]
    fn url_scheme() {
        assert_eq!(
            websocket_url("http://ha:8123"),
            "ws://ha:8123/api/websocket"
        );
        assert_eq!(
            websocket_url("https://ha.example/"),
            "wss://ha.example/api/websocket"
        );
    }

    #[test]
    fn directive_command_shape() {
        let d = json!({"header": {"name": "TurnOn"}});
        let c = directive_command(&d, None);
        assert_eq!(c["type"], "aws_hass_bridge/directive");
        assert_eq!(c["directive"], d);
        assert!(c.get("user_id").is_none());
        assert_eq!(directive_command(&d, Some("u1"))["user_id"], "u1");
    }

    #[test]
    fn result_mapping() {
        let ok = json!({"id": 3, "type": "result", "success": true, "result": {"event": {}}});
        assert_eq!(result_of(&ok).unwrap(), json!({"event": {}}));
        let err = json!({"id": 3, "type": "result", "success": false,
            "error": {"code": "unknown_command", "message": "Unknown command."}});
        let e = result_of(&err).unwrap_err();
        assert_eq!(e.code(), "ha_ws_error");
        assert!(e.to_string().contains("unknown_command"));
        // malformed error still maps to ha_ws_error
        assert_eq!(
            result_of(&json!({"success": false})).unwrap_err().code(),
            "ha_ws_error"
        );
    }

    #[tokio::test]
    async fn deliver_matches_ids() {
        let mut pending = HashMap::new();
        let (a, mut ra) = oneshot::channel();
        let (b, mut rb) = oneshot::channel();
        pending.insert(1, a);
        pending.insert(2, b);
        let ok =
            |id: u64, v: Value| json!({"id": id, "type": "result", "success": true, "result": v});
        assert!(deliver(&mut pending, &ok(2, json!("two"))));
        assert!(!deliver(&mut pending, &ok(9, json!("x"))));
        assert_eq!(rb.try_recv().unwrap().unwrap(), json!("two"));
        assert!(ra.try_recv().is_err()); // still waiting
        assert_eq!(pending.len(), 1);
    }

    /// Plays the session side: answers every command with its own directive name.
    fn fake_session(mut link: WsLink) -> tokio::task::JoinHandle<Vec<Value>> {
        link.state.connected.store(true, Ordering::Release);
        tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(Cmd { payload, reply }) = link.rx.recv().await {
                let name = payload["directive"]["header"]["name"].clone();
                let _ = reply.send(Ok(json!({"event": {"header": {"name": name}}})));
                seen.push(payload);
            }
            seen
        })
    }

    fn directive(name: &str) -> Value {
        json!({"header": {"namespace": "Alexa", "name": name}})
    }

    #[tokio::test]
    async fn routing_with_user_ids_and_parallel_calls() {
        let (api, link) = api_channel(Duration::from_secs(2), vec![]);
        link.state
            .users
            .lock()
            .unwrap()
            .insert("alice".into(), "uid-alice".into());
        let session = fake_session(link);
        let api = Arc::new(api);
        let mut tasks = Vec::new();
        for i in 0..20 {
            let api = api.clone();
            tasks.push(tokio::spawn(async move {
                let d = directive(&format!("D{i}"));
                let name = if i % 2 == 0 { Some("alice") } else { None };
                let r = api
                    .directive(
                        Caller {
                            name,
                            token: "t",
                            user_id: None,
                        },
                        &d,
                    )
                    .await
                    .unwrap();
                (i, r)
            }));
        }
        for t in tasks {
            let (i, r) = t.await.unwrap();
            assert_eq!(r["event"]["header"]["name"], format!("D{i}"));
        }
        drop(api);
        let seen = session.await.unwrap();
        assert_eq!(seen.len(), 20);
        for p in seen {
            let n: u32 = p["directive"]["header"]["name"].as_str().unwrap()[1..]
                .parse()
                .unwrap();
            // even: caller alice -> user id; odd: bridge itself or unknown caller -> none
            assert_eq!(
                p.get("user_id").and_then(Value::as_str),
                n.is_multiple_of(2).then_some("uid-alice")
            );
            assert_eq!(p["type"], CMD_DIRECTIVE);
        }
    }

    #[tokio::test]
    async fn caller_without_resolved_user_has_no_user_id() {
        let (api, link) = api_channel(Duration::from_secs(2), vec![]);
        let session = fake_session(link);
        api.directive(
            Caller {
                name: Some("bob"),
                token: "t",
                user_id: None,
            },
            &directive("X"),
        )
        .await
        .unwrap();
        drop(api);
        assert!(session.await.unwrap()[0].get("user_id").is_none());
    }

    #[tokio::test]
    async fn error_mapping_not_connected_timeout_lost_and_ws_error() {
        // not connected
        let (api, link) = api_channel(Duration::from_millis(100), vec![]);
        let e = api.call(json!({})).await.unwrap_err();
        assert_eq!(e.code(), "ha_unreachable");
        // connected, but nobody answers
        link.state.connected.store(true, Ordering::Release);
        let e = api.call(json!({})).await.unwrap_err();
        assert_eq!(e.code(), "ha_unreachable");
        assert!(e.to_string().contains("in time"));
        // the session drops the reply (connection lost)
        let mut link = link;
        let t = tokio::spawn(async move {
            let cmd = link.rx.recv().await;
            drop(cmd);
        });
        let e = api.call(json!({})).await.unwrap_err();
        assert_eq!(e.code(), "ha_unreachable");
        t.await.unwrap();
        // an error result of HA
        let (api, mut link) = api_channel(Duration::from_secs(1), vec![]);
        link.state.connected.store(true, Ordering::Release);
        tokio::spawn(async move {
            if let Some(Cmd { reply, .. }) = link.rx.recv().await {
                let msg = json!({"id": 1, "success": false,
                    "error": {"code": "not_found", "message": "unknown user_id"}});
                let _ = reply.send(result_of(&msg));
            }
        });
        let e = api.call(json!({})).await.unwrap_err();
        assert_eq!(e.code(), "ha_ws_error");
    }

    #[tokio::test]
    async fn full_queue_is_unreachable() {
        let (api, link) = api_channel(Duration::from_millis(50), vec![]);
        link.state.connected.store(true, Ordering::Release);
        let _hold = link; // never read
        let mut last = None;
        for _ in 0..=COMMAND_QUEUE {
            last = Some(api.tx.try_send(Cmd {
                payload: json!({}),
                reply: oneshot::channel().0,
            }));
        }
        assert!(last.unwrap().is_err());
        assert_eq!(
            api.call(json!({})).await.unwrap_err().code(),
            "ha_unreachable"
        );
    }
}
