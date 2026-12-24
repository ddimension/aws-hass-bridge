//! Cameras exposed by the bridge itself: Alexa WebRTC signalling via WHEP. HA is not involved.

use crate::config::{CameraConfig, Config};
use crate::exposure::{Exposure, Registry};
use crate::ha_http::message_id;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

pub const PREFIX: &str = "camera#";
pub const RTC: &str = "Alexa.RTCSessionController";
const WHEP_TIMEOUT: Duration = Duration::from_secs(4);
const DELETE_TIMEOUT: Duration = Duration::from_secs(2);
const SESSION_TTL: Duration = Duration::from_secs(3600);

pub fn is_camera_endpoint(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// Alexa endpoint object for the discovery message.
pub fn endpoint(cam: &CameraConfig) -> Value {
    json!({
        "endpointId": cam.endpoint_id(),
        "manufacturerName": "aws-hass-bridge",
        "description": cam.description(),
        "friendlyName": cam.name,
        "displayCategories": ["CAMERA"],
        "cookie": {},
        "capabilities": [
            {"type": "AlexaInterface", "interface": "Alexa", "version": "3"},
            {"type": "AlexaInterface", "interface": RTC, "version": "3",
             "configuration": {"isFullDuplexAudioSupported": cam.two_way_audio}},
            {"type": "AlexaInterface", "interface": "Alexa.EndpointHealth", "version": "3.1",
             "properties": {"supported": [{"name": "connectivity"}],
                            "proactivelyReported": true, "retrievable": true}}
        ]
    })
}

/// Endpoint a camera attaches to: forced by `attach_to`, else the endpoint of the HA device of
/// `ha_entity` (cookie `ahb_device` = device id); with several, the one other entities were merged into.
fn attach_target(cam: &CameraConfig, endpoints: &[Value], registry: &Registry) -> Option<String> {
    let id_of = |e: &Value| crate::exposure::endpoint_id(e).map(str::to_string);
    match cam.attach_to.as_deref() {
        Some("") => None,
        Some(entity) => {
            let want = entity.replacen('.', "#", 1);
            endpoints.iter().filter_map(id_of).find(|i| *i == want)
        }
        None => {
            let device = registry.entity_device.get(cam.ha_entity.as_deref()?)?;
            let mut hits: Vec<&Value> = endpoints
                .iter()
                .filter(|e| {
                    e.pointer("/cookie/ahb_device").and_then(Value::as_str) == Some(device.as_str())
                })
                .collect();
            hits.sort_by_key(|e| {
                (
                    e.pointer("/cookie/ahb_merged").is_none(),
                    id_of(e).unwrap_or_default(),
                )
            });
            hits.first().and_then(|e| id_of(e))
        }
    }
}

/// Adds the camera endpoints and their visibility. A camera replaces an HA endpoint with the same id.
/// A camera is attached to an HA endpoint (see `attach_target`) when every caller who sees that endpoint
/// may see the camera: the endpoint gets the camera capability, name and category instead of a separate
/// camera endpoint. Returns attached endpoint id -> camera id.
pub fn add_to_exposure(
    exposure: &mut Exposure,
    cfg: &Config,
    linked: &crate::exposure::Linked,
    registry: &Registry,
) -> BTreeMap<String, String> {
    let mut attached = BTreeMap::new();
    for cam in &cfg.cameras {
        let callers: Vec<String> = crate::exposure::effective_names(cfg, linked)
            .into_iter()
            .filter(|c| cam.allows(c))
            .collect(); // sorted
        let id = cam.endpoint_id();
        exposure
            .endpoints
            .retain(|e| crate::exposure::endpoint_id(e) != Some(id.as_str()));
        exposure.visibility.remove(&id);
        if callers.is_empty() {
            continue;
        }
        if let Some(target) = attach_target(cam, &exposure.endpoints, registry) {
            let seen_by = exposure
                .visibility
                .get(&target)
                .cloned()
                .unwrap_or_default();
            if !seen_by.is_empty()
                && seen_by.iter().all(|c| cam.allows(c))
                && let Some(ep) = exposure
                    .endpoints
                    .iter_mut()
                    .find(|e| crate::exposure::endpoint_id(e) == Some(target.as_str()))
            {
                attach(ep, cam);
                attached.insert(target, cam.id.clone());
                continue;
            }
            tracing::info!(camera = %cam.id, %target, "camera not attached: callers differ");
        }
        exposure.visibility.insert(id, callers);
        exposure.endpoints.push(endpoint(cam));
    }
    attached
}

fn attach(ep: &mut Value, cam: &CameraConfig) {
    ep["friendlyName"] = json!(cam.name);
    // CAMERA first: Amazon's camera template uses only CAMERA, and the app shows the live view only
    // when it comes first (tested 2026-12-10: MOTION_SENSOR first hid the video)
    let mut cats: Vec<Value> = vec![json!("CAMERA")];
    if let Some(old) = ep["displayCategories"].as_array() {
        cats.extend(old.iter().filter(|c| c.as_str() != Some("CAMERA")).cloned());
    }
    ep["displayCategories"] = json!(cats);
    if let Some(caps) = ep["capabilities"].as_array_mut()
        && !caps.iter().any(|c| c["interface"] == RTC)
    {
        caps.push(
            json!({"type": "AlexaInterface", "interface": RTC, "version": "3",
                             "configuration": {"isFullDuplexAudioSupported": cam.two_way_audio}}),
        );
    }
}

pub fn iso8601(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = ((secs / 86400) as i64, secs % 86400);
    // civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000 / 10
    )
}

/// StateReport with `EndpointHealth.connectivity = OK`.
pub fn state_report(endpoint_id: &str, now_ms: u64) -> Value {
    json!({
        "event": {
            "header": {"namespace": "Alexa", "name": "StateReport",
                       "messageId": message_id(), "payloadVersion": "3"},
            "endpoint": {"endpointId": endpoint_id},
            "payload": {}
        },
        "context": {"properties": [{
            "namespace": "Alexa.EndpointHealth", "name": "connectivity",
            "value": {"value": "OK"},
            "timeOfSample": iso8601(now_ms), "uncertaintyInMilliseconds": 0
        }]}
    })
}

/// Drops candidates Alexa cannot use from an SDP answer. Line endings are preserved.
/// Removed: IPv6 candidates; host candidates whose IP is not in `ice_hosts` (if `ice_hosts` is
/// empty: loopback and link-local ones, and host names such as mDNS). srflx/relay IPv4 are kept.
pub fn filter_candidates(sdp: &str, ice_hosts: &[String]) -> String {
    sdp.split_inclusive('\n')
        .filter(|line| keep_line(line.trim_end_matches(['\r', '\n']), ice_hosts))
        .collect()
}

fn keep_line(line: &str, ice_hosts: &[String]) -> bool {
    let Some(rest) = line.strip_prefix("a=candidate:") else {
        return true;
    };
    let f: Vec<&str> = rest.split_whitespace().collect();
    // foundation component protocol priority ip port "typ" type
    let (Some(ip), Some(typ)) = (
        f.get(4),
        f.iter()
            .position(|t| *t == "typ")
            .and_then(|i| f.get(i + 1)),
    ) else {
        return true;
    };
    if ip.contains(':') {
        return false;
    }
    if *typ != "host" {
        return true;
    }
    if !ice_hosts.is_empty() {
        return ice_hosts.iter().any(|h| h == ip);
    }
    ip.parse::<Ipv4Addr>()
        .is_ok_and(|a| !a.is_loopback() && !a.is_link_local() && !a.is_unspecified())
}

/// Resolves a `Location` header against the WHEP URL.
pub fn resolve_location(base: &str, location: &str) -> Option<String> {
    reqwest::Url::parse(base)
        .ok()?
        .join(location)
        .ok()
        .map(String::from)
}

pub struct WhepAnswer {
    pub sdp: String,
    /// Absolute session URL (for DELETE), if the server sent one.
    pub location: Option<String>,
}

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The HTTP side of WHEP. Errors are short texts that never contain the URL.
pub trait Whep: Send + Sync {
    /// `auth`: optional `user:password` for HTTP Basic auth (camera `whep_auth`).
    fn offer<'a>(
        &'a self,
        url: &'a str,
        auth: Option<&'a str>,
        sdp: String,
    ) -> BoxFut<'a, Result<WhepAnswer, String>>;
    fn delete<'a>(&'a self, url: &'a str, auth: Option<&'a str>) -> BoxFut<'a, Result<(), String>>;
}

pub struct ReqwestWhep {
    client: reqwest::Client,
}

impl ReqwestWhep {
    pub fn new() -> reqwest::Result<ReqwestWhep> {
        Ok(ReqwestWhep {
            client: reqwest::Client::builder()
                .timeout(WHEP_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }
}

/// Builds the request; with `auth` (`user:password`) the Authorization header is set to exactly
/// that Basic value, replacing any header reqwest derived from userinfo in the URL.
fn build_request(
    rb: reqwest::RequestBuilder,
    auth: Option<&str>,
) -> Result<reqwest::Request, String> {
    let mut req = rb.build().map_err(|e| e.without_url().to_string())?;
    if let Some(a) = auth.filter(|a| a.contains(':')) {
        use base64::Engine as _;
        let v = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(a)
        );
        let mut v = reqwest::header::HeaderValue::from_str(&v)
            .map_err(|_| "invalid WHEP credentials".to_string())?;
        v.set_sensitive(true);
        req.headers_mut().insert(reqwest::header::AUTHORIZATION, v);
    }
    Ok(req)
}

/// Credentials go only to the origin of the configured WHEP URL.
fn same_origin(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

impl Whep for ReqwestWhep {
    fn offer<'a>(
        &'a self,
        url: &'a str,
        auth: Option<&'a str>,
        sdp: String,
    ) -> BoxFut<'a, Result<WhepAnswer, String>> {
        Box::pin(async move {
            let err = |e: reqwest::Error| e.without_url().to_string();
            let rb = self
                .client
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, "application/sdp")
                .body(sdp);
            let req = build_request(rb, auth)?;
            let resp = self.client.execute(req).await.map_err(err)?;
            let status = resp.status();
            if status.as_u16() != 201 {
                return Err(format!("WHEP server answered HTTP {}", status.as_u16()));
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|l| resolve_location(url, l));
            let sdp = resp.text().await.map_err(err)?;
            Ok(WhepAnswer { sdp, location })
        })
    }

    fn delete<'a>(&'a self, url: &'a str, auth: Option<&'a str>) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let rb = self.client.delete(url).timeout(DELETE_TIMEOUT);
            let req = build_request(rb, auth)?;
            let resp = self
                .client
                .execute(req)
                .await
                .map_err(|e| e.without_url().to_string())?;
            if resp.status().is_success() {
                Ok(())
            } else {
                Err(format!("HTTP {}", resp.status().as_u16()))
            }
        })
    }
}

/// `sessionId -> WHEP session URL`, entries expire after an hour. The URL is a secret.
#[derive(Default)]
pub struct Sessions(Mutex<HashMap<String, (String, Instant)>>);

impl Sessions {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, (String, Instant)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn insert(&self, session: &str, location: String) {
        let mut m = self.map();
        m.retain(|_, (_, t)| t.elapsed() < SESSION_TTL);
        m.insert(session.to_string(), (location, Instant::now()));
    }

    pub fn take(&self, session: &str) -> Option<String> {
        let mut m = self.map();
        m.retain(|_, (_, t)| t.elapsed() < SESSION_TTL);
        m.remove(session).map(|(l, _)| l)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map().len()
    }
}

fn event(name: &str, camera_id: &str, correlation: Option<&str>, payload: Value) -> Value {
    let mut header = json!({"namespace": RTC, "name": name,
                            "messageId": message_id(), "payloadVersion": "3"});
    if let Some(c) = correlation {
        header["correlationToken"] = json!(c);
    }
    json!({"event": {"header": header,
                     "endpoint": {"endpointId": camera_id}, "payload": payload}})
}

/// Answers an RTCSessionController directive. `Err` is the response error code of the protocol.
pub async fn handle_directive(
    cam: &CameraConfig,
    whep: &dyn Whep,
    sessions: &Sessions,
    directive: &Value,
) -> Result<Value, String> {
    let header = |k: &str| {
        directive
            .pointer(&format!("/header/{k}"))
            .and_then(Value::as_str)
    };
    if header("namespace") != Some(RTC) {
        return Err("invalid_directive".into());
    }
    // the camera's own endpoint, or the HA endpoint it is attached to
    let id = directive
        .pointer("/endpoint/endpointId")
        .and_then(Value::as_str)
        .map_or_else(|| cam.endpoint_id(), str::to_string);
    let correlation = header("correlationToken");
    let session = directive
        .pointer("/payload/sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid_directive".to_string())?;
    match header("name") {
        Some("InitiateSessionWithOffer") => {
            let offer = directive
                .pointer("/payload/offer/value")
                .and_then(Value::as_str)
                .ok_or_else(|| "invalid_directive".to_string())?;
            debug!(camera = %cam.id, offer = %offer, "SDP offer");
            info!(camera = %cam.id, offer_len = offer.len(), "WHEP offer");
            let answer = whep
                .offer(
                    cam.whep.expose(),
                    cam.whep_auth.as_ref().map(crate::config::Secret::expose),
                    offer.to_string(),
                )
                .await
                .map_err(|e| {
                    warn!(camera = %cam.id, "WHEP failed: {e}");
                    "endpoint_unreachable".to_string()
                })?;
            let filtered = filter_candidates(&answer.sdp, &cam.ice_hosts);
            debug!(camera = %cam.id, answer = %filtered, "SDP answer");
            info!(camera = %cam.id, answer_len = filtered.len(), "WHEP answer");
            if let Some(l) = answer.location {
                sessions.insert(session, l);
            }
            Ok(event(
                "AnswerGeneratedForSession",
                &id,
                correlation,
                json!({"answer": {"format": "SDP", "value": filtered}}),
            ))
        }
        Some("SessionConnected") => {
            info!(camera = %cam.id, "session connected");
            Ok(event(
                "SessionConnected",
                &id,
                correlation,
                json!({"sessionId": session}),
            ))
        }
        Some("SessionDisconnected") => {
            if let Some(location) = sessions.take(session)
                && let Err(e) = whep
                    .delete(
                        &location,
                        cam.whep_auth
                            .as_ref()
                            .map(crate::config::Secret::expose)
                            .filter(|_| same_origin(cam.whep.expose(), &location)),
                    )
                    .await
            {
                warn!(camera = %cam.id, "WHEP DELETE failed: {e}");
            }
            info!(camera = %cam.id, "session disconnected");
            Ok(event(
                "SessionDisconnected",
                &id,
                correlation,
                json!({"sessionId": session}),
            ))
        }
        _ => Err("invalid_directive".into()),
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;

    pub const SDP: &str = "v=0\r\n\
a=candidate:1 1 udp 2130706431 192.0.2.8 8189 typ host\r\n\
a=candidate:2 1 udp 2130706431 198.51.100.8 8189 typ host\r\n\
a=candidate:3 1 udp 2130706431 127.0.0.1 8189 typ host\r\n\
a=candidate:4 1 udp 2130706431 169.254.1.2 8189 typ host\r\n\
a=candidate:5 1 udp 2130706431 2001:db8::1 8189 typ host\r\n\
a=candidate:6 1 udp 1694498815 84.1.2.3 8189 typ srflx raddr 0.0.0.0 rport 8189\r\n\
a=candidate:7 1 udp 16777215 5.6.7.8 3478 typ relay raddr 1.2.3.4 rport 5\r\n\
a=candidate:8 1 udp 1694498815 2001:db8::2 8189 typ srflx\r\n\
a=candidate:9 1 udp 2130706431 abcd.local 8189 typ host\r\n\
a=end-of-candidates\r\n";

    #[derive(Default)]
    pub struct FakeWhep {
        pub fail: bool,
        pub offers: Mutex<Vec<(String, String)>>,
        pub deletes: Mutex<Vec<String>>,
        /// auth received per offer / delete call
        pub offer_auth: Mutex<Vec<Option<String>>>,
        pub delete_auth: Mutex<Vec<Option<String>>>,
    }

    impl Whep for FakeWhep {
        fn offer<'a>(
            &'a self,
            url: &'a str,
            auth: Option<&'a str>,
            sdp: String,
        ) -> BoxFut<'a, Result<WhepAnswer, String>> {
            Box::pin(async move {
                self.offer_auth.lock().unwrap().push(auth.map(String::from));
                self.offers.lock().unwrap().push((url.to_string(), sdp));
                if self.fail {
                    return Err("WHEP server answered HTTP 404".into());
                }
                Ok(WhepAnswer {
                    sdp: SDP.to_string(),
                    location: Some("http://cam:8889/secret/garden/whep/sess1".into()),
                })
            })
        }
        fn delete<'a>(
            &'a self,
            url: &'a str,
            auth: Option<&'a str>,
        ) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async move {
                self.delete_auth
                    .lock()
                    .unwrap()
                    .push(auth.map(String::from));
                self.deletes.lock().unwrap().push(url.to_string());
                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::*;
    use std::sync::Arc;

    fn cfg() -> Config {
        Config::parse(
            r#"thing = "t"
[ha]
url = "http://ha"
token_file = "x"
[callers.alice]
[callers.bob]
[[cameras]]
id = "gardencam"
name = "Gardencam"
whep = "http://cam:8889/secret/garden/whep"
callers = ["alice"]
ice_hosts = ["192.0.2.8"]
ha_entity = "camera.gardencam_main"
[[cameras]]
id = "door"
name = "Door"
whep = "https://cam/door/whep"
two_way_audio = true
"#,
        )
        .unwrap()
    }

    fn lines(s: &str) -> Vec<&str> {
        s.split("\r\n")
            .filter(|l| l.starts_with("a=candidate:"))
            .collect()
    }

    #[test]
    fn filter_with_ice_hosts() {
        let out = filter_candidates(SDP, &["192.0.2.8".to_string()]);
        let ids: Vec<char> = lines(&out)
            .iter()
            .filter_map(|l| l.chars().nth("a=candidate:".len()))
            .collect();
        assert_eq!(ids, ['1', '6', '7']);
        assert!(out.starts_with("v=0\r\n") && out.ends_with("a=end-of-candidates\r\n"));
        assert!(!out.contains('\n') || out.matches('\n').count() == out.matches("\r\n").count());
    }

    #[test]
    fn filter_without_ice_hosts() {
        let out = filter_candidates(SDP, &[]);
        let ids: Vec<char> = lines(&out)
            .iter()
            .filter_map(|l| l.chars().nth("a=candidate:".len()))
            .collect();
        assert_eq!(ids, ['1', '2', '6', '7']);
    }

    #[test]
    fn filter_keeps_lf_only_and_foreign_lines() {
        let out = filter_candidates(
            "m=video 9\na=candidate:1 1 udp 1 ::1 9 typ host\na=mid:0",
            &[],
        );
        assert_eq!(out, "m=video 9\na=mid:0");
    }

    #[test]
    fn location_resolution() {
        assert_eq!(
            resolve_location("http://h:8889/p/garden/whep", "/p/garden/whep/abc").as_deref(),
            Some("http://h:8889/p/garden/whep/abc")
        );
        assert_eq!(
            resolve_location("http://h:8889/p/garden/whep", "abc").as_deref(),
            Some("http://h:8889/p/garden/abc")
        );
        assert_eq!(
            resolve_location("http://h/x", "http://o/y").as_deref(),
            Some("http://o/y")
        );
    }

    #[test]
    fn iso_time() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00.00Z");
        assert_eq!(iso8601(1_781_000_000_123), "2026-06-09T10:13:20.12Z");
        assert_eq!(iso8601(951_782_400_000), "2000-02-29T00:00:00.00Z");
    }

    #[test]
    fn endpoint_shape() {
        let c = cfg();
        let e = endpoint(&c.cameras[1]);
        assert_eq!(e["endpointId"], "camera#door");
        assert_eq!(e["description"], "Camera via aws-hass-bridge");
        assert_eq!(e["displayCategories"], json!(["CAMERA"]));
        assert_eq!(e["capabilities"][1]["interface"], RTC);
        assert_eq!(
            e["capabilities"][1]["configuration"]["isFullDuplexAudioSupported"],
            true
        );
        assert_eq!(e["capabilities"][2]["version"], "3.1");
        assert_eq!(e["capabilities"][2]["properties"]["retrievable"], true);
    }

    #[test]
    fn exposure_includes_cameras_per_caller() {
        let c = cfg();
        let mut ex = Exposure {
            endpoints: vec![
                json!({"endpointId":"camera#door"}),
                json!({"endpointId":"light#a"}),
            ],
            visibility: [
                ("light#a".to_string(), vec!["alice".to_string()]),
                ("camera#door".to_string(), vec!["x".to_string()]),
            ]
            .into(),
        };
        add_to_exposure(&mut ex, &c, &Default::default(), &Registry::default());
        assert_eq!(ex.endpoints.len(), 3);
        assert_eq!(ex.visibility["camera#gardencam"], ["alice"]);
        assert_eq!(ex.visibility["camera#door"], ["alice", "bob"]);
        assert_eq!(ex.visibility["light#a"], ["alice"]);
        assert_eq!(
            ex.endpoints
                .iter()
                .filter(|e| e["endpointId"] == "camera#door")
                .count(),
            1
        );
        // endpoints are part of the discovery hash
        let h1 = ahb_protocol::discovery_hash(&ex.endpoints);
        let mut none = Exposure::default();
        add_to_exposure(
            &mut none,
            &Config::parse("thing = \"t\"\n[ha]\nurl = \"http://h\"\ntoken_file = \"x\"\n")
                .unwrap(),
            &Default::default(),
            &Registry::default(),
        );
        assert_ne!(h1, ahb_protocol::discovery_hash(&none.endpoints));
    }

    #[test]
    fn linked_callers_see_cameras_without_caller_list() {
        use crate::exposure::{Linked, LinkedCaller};
        let c = Config::parse("thing = \"t\"\n[ha]\nurl = \"http://h\"\ntoken_file = \"x\"\n[callers.alice]\n[[cameras]]\nid = \"all\"\nname = \"All\"\nwhep = \"http://w\"\n[[cameras]]\nid = \"own\"\nname = \"Own\"\nwhep = \"http://w\"\ncallers = [\"alice\"]\n").unwrap();
        let linked = Linked::from([("acct-1".to_string(), LinkedCaller::default())]);
        let mut ex = Exposure::default();
        add_to_exposure(&mut ex, &c, &linked, &Registry::default());
        assert_eq!(ex.visibility["camera#all"], ["acct-1", "alice"]);
        assert_eq!(ex.visibility["camera#own"], ["alice"]);
    }

    fn reg() -> Registry {
        let mut r = Registry::default();
        r.entity_device
            .insert("camera.gardencam_main".into(), "dev-garden".into());
        r
    }

    fn ha_ep(id: &str, device: &str, merged: bool) -> Value {
        let mut cookie = json!({"ahb_device": device});
        if merged {
            cookie["ahb_merged"] = json!("light.gardencam_floodlight");
        }
        json!({"endpointId": id, "friendlyName": "x", "displayCategories": ["MOTION_SENSOR"],
               "cookie": cookie, "capabilities": [{"interface": "Alexa.MotionSensor"}]})
    }

    #[test]
    fn camera_attaches_to_same_named_device() {
        let c = cfg();
        let mut ex = Exposure {
            endpoints: vec![
                ha_ep("switch#gardencam_siren", "dev-garden", false),
                ha_ep("binary_sensor#gardencam_motion", "dev-garden", true),
                ha_ep("light#a", "dev-other", false),
            ],
            visibility: [
                (
                    "switch#gardencam_siren".to_string(),
                    vec!["alice".to_string()],
                ),
                (
                    "binary_sensor#gardencam_motion".to_string(),
                    vec!["alice".to_string()],
                ),
                ("light#a".to_string(), vec!["alice".to_string()]),
            ]
            .into(),
        };
        let attached = add_to_exposure(&mut ex, &c, &Default::default(), &reg());
        assert_eq!(attached["binary_sensor#gardencam_motion"], "gardencam");
        assert!(!ex.visibility.contains_key("camera#gardencam"));
        let ep = ex
            .endpoints
            .iter()
            .find(|e| e["endpointId"] == "binary_sensor#gardencam_motion")
            .unwrap();
        assert_eq!(ep["friendlyName"], "Gardencam");
        assert_eq!(ep["displayCategories"], json!(["CAMERA", "MOTION_SENSOR"]));
        assert!(
            ep["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["interface"] == RTC)
        );
        // "door" has no ha_entity: stays its own endpoint
        assert!(ex.visibility.contains_key("camera#door"));
    }

    #[test]
    fn camera_not_attached_when_callers_differ_or_disabled() {
        let c = cfg();
        let mk = || Exposure {
            endpoints: vec![ha_ep("binary_sensor#gardencam_motion", "dev-garden", false)],
            visibility: [(
                "binary_sensor#gardencam_motion".to_string(),
                vec!["alice".to_string(), "bob".to_string()],
            )]
            .into(),
        };
        let mut ex = mk();
        assert!(add_to_exposure(&mut ex, &c, &Default::default(), &reg()).is_empty());
        assert!(ex.visibility.contains_key("camera#gardencam"));

        let mut off = Config::parse(&format!("{}\nattach_to = \"\"\n", "thing = \"t\"\n[ha]\nurl = \"http://h\"\ntoken_file = \"x\"\n[callers.alice]\n[[cameras]]\nid = \"gardencam\"\nname = \"Gardencam\"\nwhep = \"http://w\"\nha_entity = \"camera.gardencam_main\""))
            .unwrap();
        let mut ex = mk();
        ex.visibility.insert(
            "binary_sensor#gardencam_motion".into(),
            vec!["alice".into()],
        );
        assert!(add_to_exposure(&mut ex, &off, &Default::default(), &reg()).is_empty());
        off.cameras[0].attach_to = Some("binary_sensor.gardencam_motion".into());
        let mut ex = mk();
        ex.visibility.insert(
            "binary_sensor#gardencam_motion".into(),
            vec!["alice".into()],
        );
        assert_eq!(
            add_to_exposure(&mut ex, &off, &Default::default(), &reg()).len(),
            1
        );
    }

    #[test]
    fn state_report_shape() {
        let r = state_report("camera#door", 1_781_000_000_123);
        assert_eq!(r["event"]["header"]["name"], "StateReport");
        assert_eq!(r["event"]["endpoint"]["endpointId"], "camera#door");
        let p = &r["context"]["properties"][0];
        assert_eq!(p["namespace"], "Alexa.EndpointHealth");
        assert_eq!(p["name"], "connectivity");
        assert_eq!(p["value"], json!({"value":"OK"}));
        assert_eq!(p["timeOfSample"], "2026-06-09T10:13:20.12Z");
        assert_eq!(p["uncertaintyInMilliseconds"], 0);
    }

    fn directive(name: &str, payload: Value) -> Value {
        json!({"header":{"namespace":RTC,"name":name,"messageId":"m","correlationToken":"ct","payloadVersion":"3"},
               "endpoint":{"endpointId":"camera#gardencam","scope":{"token":"bridge"}},
               "payload":payload})
    }

    #[tokio::test]
    async fn offer_happy_path() {
        let c = cfg();
        let (w, s) = (FakeWhep::default(), Sessions::default());
        let d = directive(
            "InitiateSessionWithOffer",
            json!({"sessionId":"s1","offer":{"format":"SDP","value":"v=0\r\nOFFER"}}),
        );
        let r = handle_directive(&c.cameras[0], &w, &s, &d).await.unwrap();
        let h = &r["event"]["header"];
        assert_eq!(h["namespace"], RTC);
        assert_eq!(h["name"], "AnswerGeneratedForSession");
        assert_eq!(h["correlationToken"], "ct");
        assert_eq!(r["event"]["endpoint"]["endpointId"], "camera#gardencam");
        let answer = r["event"]["payload"]["answer"]["value"].as_str().unwrap();
        assert_eq!(r["event"]["payload"]["answer"]["format"], "SDP");
        assert_eq!(answer, filter_candidates(SDP, &c.cameras[0].ice_hosts));
        assert!(!answer.contains("198.51.100.8"));
        assert_eq!(w.offers.lock().unwrap()[0].1, "v=0\r\nOFFER");
        assert_eq!(
            w.offers.lock().unwrap()[0].0,
            "http://cam:8889/secret/garden/whep"
        );
        assert_eq!(s.len(), 1);
    }

    fn auth_cfg(extra: &str) -> Config {
        auth_cfg_for("http://cam:8889/api/webrtc?src=g", extra)
    }

    fn auth_cfg_for(whep: &str, extra: &str) -> Config {
        Config::parse(&format!(
            "thing = \"t\"\n[ha]\nurl = \"http://ha\"\ntoken_file = \"x\"\n[[cameras]]\nid = \"g\"\nname = \"G\"\nwhep = \"{whep}\"\n{extra}"
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn whep_auth_is_sent_on_offer_and_delete() {
        let c = auth_cfg("whep_auth = \"user:pa:ss\"\n");
        let (w, s) = (FakeWhep::default(), Sessions::default());
        let offer = directive(
            "InitiateSessionWithOffer",
            json!({"sessionId":"s1","offer":{"format":"SDP","value":"v=0"}}),
        );
        handle_directive(&c.cameras[0], &w, &s, &offer)
            .await
            .unwrap();
        let off = directive("SessionDisconnected", json!({"sessionId":"s1"}));
        handle_directive(&c.cameras[0], &w, &s, &off).await.unwrap();
        assert_eq!(
            *w.offer_auth.lock().unwrap(),
            [Some("user:pa:ss".to_string())]
        );
        assert_eq!(
            *w.delete_auth.lock().unwrap(),
            [Some("user:pa:ss".to_string())]
        );
    }

    #[tokio::test]
    async fn no_auth_when_whep_auth_unset() {
        let c = auth_cfg("");
        let (w, s) = (FakeWhep::default(), Sessions::default());
        let offer = directive(
            "InitiateSessionWithOffer",
            json!({"sessionId":"s1","offer":{"format":"SDP","value":"v=0"}}),
        );
        handle_directive(&c.cameras[0], &w, &s, &offer)
            .await
            .unwrap();
        let off = directive("SessionDisconnected", json!({"sessionId":"s1"}));
        handle_directive(&c.cameras[0], &w, &s, &off).await.unwrap();
        assert_eq!(*w.offer_auth.lock().unwrap(), [None]);
        assert_eq!(*w.delete_auth.lock().unwrap(), [None]);
    }

    #[test]
    fn request_has_exactly_one_authorization_header() {
        let client = reqwest::Client::new();
        let req = build_request(client.post("http://h/x"), Some("user:pa:ss")).unwrap();
        // base64("user:pa:ss")
        let v: Vec<_> = req
            .headers()
            .get_all(reqwest::header::AUTHORIZATION)
            .iter()
            .collect();
        assert_eq!(v, ["Basic dXNlcjpwYTpzcw=="]);
        assert!(v[0].is_sensitive());
        // userinfo in the URL: whep_auth wins, still a single header
        let req = build_request(client.post("http://urs:pw@h/x"), Some("user:pa:ss")).unwrap();
        let v: Vec<_> = req
            .headers()
            .get_all(reqwest::header::AUTHORIZATION)
            .iter()
            .collect();
        assert_eq!(v, ["Basic dXNlcjpwYTpzcw=="]);
        // no whep_auth: no header; userinfo of the URL is kept as reqwest does
        let req = build_request(client.delete("http://h/x"), None).unwrap();
        assert!(req.headers().get(reqwest::header::AUTHORIZATION).is_none());
    }

    #[test]
    fn origin_comparison() {
        assert!(same_origin("http://cam:8889/a?x=1", "http://cam:8889/b/c"));
        assert!(!same_origin("http://cam:8889/a", "http://cam:8890/a"));
        assert!(!same_origin("http://cam/a", "https://cam/a"));
        assert!(!same_origin("http://cam/a", "http://evil/a"));
    }

    #[tokio::test]
    async fn delete_auth_only_for_same_origin_location() {
        // FakeWhep's Location is http://cam:8889/...
        for (whep, expect) in [
            ("http://cam:8889/api/webrtc?src=g", Some("u:p".to_string())),
            ("http://other:8889/api/webrtc?src=g", None),
        ] {
            let c = auth_cfg_for(whep, "whep_auth = \"u:p\"\n");
            let cam = &c.cameras[0];
            let (w, s) = (FakeWhep::default(), Sessions::default());
            let offer = directive(
                "InitiateSessionWithOffer",
                json!({"sessionId":"s1","offer":{"format":"SDP","value":"v=0"}}),
            );
            handle_directive(cam, &w, &s, &offer).await.unwrap();
            let off = directive("SessionDisconnected", json!({"sessionId":"s1"}));
            handle_directive(cam, &w, &s, &off).await.unwrap();
            assert_eq!(*w.delete_auth.lock().unwrap(), [expect]);
        }
    }

    #[tokio::test]
    async fn offer_failure_is_unreachable() {
        let c = cfg();
        let (w, s) = (
            FakeWhep {
                fail: true,
                ..Default::default()
            },
            Sessions::default(),
        );
        let d = directive(
            "InitiateSessionWithOffer",
            json!({"sessionId":"s1","offer":{"format":"SDP","value":"x"}}),
        );
        assert_eq!(
            handle_directive(&c.cameras[0], &w, &s, &d)
                .await
                .unwrap_err(),
            "endpoint_unreachable"
        );
        assert_eq!(s.len(), 0);
    }

    #[tokio::test]
    async fn connected_and_disconnected() {
        let c = cfg();
        let (w, s) = (FakeWhep::default(), Sessions::default());
        let offer = directive(
            "InitiateSessionWithOffer",
            json!({"sessionId":"s1","offer":{"format":"SDP","value":"x"}}),
        );
        handle_directive(&c.cameras[0], &w, &s, &offer)
            .await
            .unwrap();
        let r = handle_directive(
            &c.cameras[0],
            &w,
            &s,
            &directive("SessionConnected", json!({"sessionId":"s1"})),
        )
        .await
        .unwrap();
        assert_eq!(r["event"]["header"]["name"], "SessionConnected");
        assert_eq!(r["event"]["payload"]["sessionId"], "s1");
        assert_eq!(r["event"]["header"]["correlationToken"], "ct");
        let r = handle_directive(
            &c.cameras[0],
            &w,
            &s,
            &directive("SessionDisconnected", json!({"sessionId":"s1"})),
        )
        .await
        .unwrap();
        assert_eq!(r["event"]["header"]["name"], "SessionDisconnected");
        assert_eq!(r["event"]["payload"]["sessionId"], "s1");
        assert_eq!(
            *w.deletes.lock().unwrap(),
            ["http://cam:8889/secret/garden/whep/sess1"]
        );
        assert_eq!(s.len(), 0);
        // unknown session: still answered, no DELETE
        handle_directive(
            &c.cameras[0],
            &w,
            &s,
            &directive("SessionDisconnected", json!({"sessionId":"zzz"})),
        )
        .await
        .unwrap();
        assert_eq!(w.deletes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn other_directives_are_invalid() {
        let c = cfg();
        let (w, s) = (Arc::new(FakeWhep::default()), Sessions::default());
        let mut d = directive("TurnOn", json!({}));
        d["header"]["namespace"] = json!("Alexa.PowerController");
        assert_eq!(
            handle_directive(&c.cameras[0], &*w, &s, &d)
                .await
                .unwrap_err(),
            "invalid_directive"
        );
        let d = directive("Bogus", json!({"sessionId":"s"}));
        assert_eq!(
            handle_directive(&c.cameras[0], &*w, &s, &d)
                .await
                .unwrap_err(),
            "invalid_directive"
        );
        let d = directive("InitiateSessionWithOffer", json!({"sessionId":"s"}));
        assert_eq!(
            handle_directive(&c.cameras[0], &*w, &s, &d)
                .await
                .unwrap_err(),
            "invalid_directive"
        );
    }
}
