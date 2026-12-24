//! Bridge configuration (`config.toml`, see docs/bridge.md).

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A token read from a file. Never printed.
#[derive(Default, Clone)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Secret, D::Error> {
        String::deserialize(d).map(Secret)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub thing: String,
    pub iot_endpoint: Option<String>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub ha: HaConfig,
    #[serde(default)]
    pub callers: BTreeMap<String, CallerConfig>,
    #[serde(default)]
    pub tuning: Tuning,
    #[serde(default)]
    pub cameras: Vec<CameraConfig>,
}

/// A camera that the bridge exposes to Alexa itself (WebRTC via a WHEP server).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraConfig {
    /// `[a-z0-9_]+`; the endpoint id is `camera#<id>`.
    pub id: String,
    /// Alexa friendly name.
    pub name: String,
    /// WHEP URL of the WebRTC server. Secret (may contain a secret path): never logged.
    /// Without it (and without `whep_auth`) the camera uses the HA camera `ha_entity` (source "ha").
    #[serde(default)]
    pub whep: Option<Secret>,
    /// Optional `user:password`: sent as HTTP Basic auth on every WHEP request (offer and
    /// DELETE), e.g. for go2rtc. Wins over userinfo in the `whep` URL. Secret: never logged.
    #[serde(default)]
    pub whep_auth: Option<Secret>,
    pub description: Option<String>,
    /// Callers allowed to see the camera. `None`: all callers.
    pub callers: Option<Vec<String>>,
    /// IPv4 host candidates to keep. Empty: all except loopback and link-local.
    #[serde(default)]
    pub ice_hosts: Vec<String>,
    #[serde(default)]
    pub two_way_audio: bool,
    /// Audio codec of the media server's stream (e.g. "PCMU", "opus"): moved to the front of the
    /// offer's audio payload list, so the server answers with it (go2rtc keeps the offer order).
    #[serde(default)]
    pub audio_codec: Option<String>,
    /// HA camera entity of this camera. The video is attached to the Alexa device of that entity's
    /// HA device (cookie `ahb_device` = HA device id) if one of its entities is exposed.
    #[serde(default)]
    pub ha_entity: Option<String>,
    /// Override: entity id of the Alexa device to attach to; `""`: never attach.
    #[serde(default)]
    pub attach_to: Option<String>,
}

/// Where the WebRTC session of a camera comes from.
#[derive(Debug, Clone, Copy)]
pub enum CameraSource<'a> {
    /// A WHEP server (URL, optional `user:password`).
    Whep(&'a Secret, Option<&'a Secret>),
    /// The HA camera entity, through the integration's `camera_offer` command (HA's go2rtc).
    Ha(&'a str),
}

impl CameraConfig {
    /// `None` only for an unvalidated config (`Config::parse` guarantees a source).
    pub fn source(&self) -> Option<CameraSource<'_>> {
        match (&self.whep, self.ha_entity.as_deref()) {
            (Some(w), _) => Some(CameraSource::Whep(w, self.whep_auth.as_ref())),
            (None, Some(e)) => Some(CameraSource::Ha(e)),
            (None, None) => None,
        }
    }

    pub fn endpoint_id(&self) -> String {
        format!("camera#{}", self.id)
    }

    pub fn description(&self) -> &str {
        self.description
            .as_deref()
            .unwrap_or("Camera via aws-hass-bridge")
    }

    /// Whether `caller` may see this camera.
    pub fn allows(&self, caller: &str) -> bool {
        self.callers
            .as_ref()
            .is_none_or(|l| l.iter().any(|c| c == caller))
    }
}

/// How the bridge hands Alexa directives to HA.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HaApiMode {
    /// `POST /api/alexa/smart_home` (needs `alexa: smart_home:` in configuration.yaml).
    #[default]
    Http,
    /// `aws_hass_bridge/directive` over the WebSocket (needs the `aws_hass_bridge` integration).
    Websocket,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HaConfig {
    pub url: String,
    /// WebSocket URL of HA (`ws://…/api/websocket`). Default: derived from `url`.
    /// Needed under the Supervisor, where REST and WebSocket live under different paths.
    #[serde(default)]
    pub websocket_url: Option<String>,
    /// `"http"` (default) or `"websocket"`, see docs/bridge.md.
    #[serde(default)]
    pub api: HaApiMode,
    pub token_file: PathBuf,
    #[serde(default = "default_label")]
    pub expose_label: String,
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(skip)]
    pub token: Secret,
}

impl HaConfig {
    /// Environment overrides (`AHB_HA_URL`, `AHB_HA_TOKEN_FILE`, `AHB_HA_WS_URL`), used when the
    /// bridge runs as a Supervisor add-on. Empty values are ignored.
    pub fn apply_overrides(
        &mut self,
        url: Option<&str>,
        token_file: Option<&str>,
        ws: Option<&str>,
    ) {
        if let Some(v) = non_empty(url) {
            self.url = v.to_string();
        }
        if let Some(v) = non_empty(token_file) {
            self.token_file = PathBuf::from(v);
        }
        if let Some(v) = non_empty(ws) {
            self.websocket_url = Some(v.to_string());
        }
    }

    /// WebSocket URL: the configured one, else derived from `url`.
    pub fn ws_url(&self) -> String {
        self.websocket_url
            .clone()
            .unwrap_or_else(|| crate::ha_ws::websocket_url(&self.url))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerConfig {
    /// Own HA token of the person. Without it the bridge token is used.
    pub token_file: Option<PathBuf>,
    /// Label names. `None`: all exposed entities. `Some`: only entities with one of them.
    pub labels: Option<Vec<String>>,
    #[serde(skip)]
    pub token: Secret,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tuning {
    pub state_debounce_ms: u64,
    pub discovery_debounce_ms: u64,
    pub discovery_interval_s: u64,
    pub heartbeat_interval_s: u64,
    pub request_max_age_s: u64,
    pub ha_timeout_ms: u64,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            state_debounce_ms: 500,
            discovery_debounce_ms: 5000,
            discovery_interval_s: 3600,
            heartbeat_interval_s: 60,
            request_max_age_s: 10,
            ha_timeout_ms: 3500,
        }
    }
}

impl Tuning {
    pub fn state_debounce(&self) -> Duration {
        Duration::from_millis(self.state_debounce_ms)
    }
    pub fn discovery_debounce(&self) -> Duration {
        Duration::from_millis(self.discovery_debounce_ms)
    }
    pub fn discovery_interval(&self) -> Duration {
        Duration::from_secs(self.discovery_interval_s)
    }
    pub fn heartbeat_interval(&self) -> Duration {
        Duration::from_secs(self.heartbeat_interval_s)
    }
    pub fn ha_timeout(&self) -> Duration {
        Duration::from_millis(self.ha_timeout_ms)
    }
}

/// Settings needed only when talking to AWS IoT Core.
pub struct MqttSettings<'a> {
    pub endpoint: &'a str,
    pub cert: &'a Path,
    pub key: &'a Path,
}

fn default_label() -> String {
    "Alexa Skill".into()
}

impl Config {
    /// Parses and validates the TOML text. Token files are not read.
    pub fn parse(text: &str) -> Result<Config> {
        let cfg: Config = toml::from_str(text).context("invalid config")?;
        ahb_protocol::validate_thing(&cfg.thing)?;
        let url = &cfg.ha.url;
        ensure!(
            url.starts_with("http://") || url.starts_with("https://"),
            "ha.url must start with http:// or https://"
        );
        if cfg.callers.keys().any(|c| c.is_empty()) {
            bail!("caller names must not be empty");
        }
        let mut seen = std::collections::HashSet::new();
        for cam in &cfg.cameras {
            let id = &cam.id;
            ensure!(
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "camera id `{id}` must match [a-z0-9_]+"
            );
            ensure!(seen.insert(id.as_str()), "duplicate camera id `{id}`");
            ensure!(!cam.name.trim().is_empty(), "camera `{id}`: name is empty");
            match &cam.whep {
                Some(w) => {
                    let whep = w.expose();
                    ensure!(
                        (whep.starts_with("http://") || whep.starts_with("https://"))
                            && reqwest::Url::parse(whep).is_ok(),
                        "camera `{id}`: whep must be an http:// or https:// URL"
                    );
                }
                None => {
                    ensure!(
                        cam.whep_auth.is_none(),
                        "camera `{id}`: whep_auth needs whep"
                    );
                    ensure!(
                        cam.ha_entity
                            .as_deref()
                            .is_some_and(|e| e.starts_with("camera.") && e.len() > 7),
                        "camera `{id}`: set either whep, or ha_entity = \"camera.<name>\" to use the HA camera"
                    );
                    ensure!(
                        cfg.ha.api == HaApiMode::Websocket,
                        "camera `{id}`: a camera without whep (source \"ha\") needs ha.api = \"websocket\""
                    );
                }
            }
            if let Some(a) = &cam.whep_auth {
                ensure!(
                    a.expose()
                        .split_once(':')
                        .is_some_and(|(u, _)| !u.is_empty()),
                    "camera `{id}`: whep_auth must be \"user:password\" (non-empty user)"
                );
            }
            for c in cam.callers.iter().flatten() {
                // config callers, or linked accounts (`acct-` + 12 hex, assigned in HA, docs/linking.md)
                let linked = c.strip_prefix("acct-").is_some_and(|h| {
                    h.len() == 12
                        && h.bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                });
                ensure!(
                    cfg.callers.contains_key(c) || linked,
                    "camera `{id}`: unknown caller `{c}` (config caller or acct-<12 hex>)"
                );
            }
            for h in &cam.ice_hosts {
                ensure!(
                    h.parse::<std::net::Ipv4Addr>().is_ok(),
                    "camera `{id}`: ice_hosts entry `{h}` is not an IPv4 address"
                );
            }
        }
        let t = &cfg.tuning;
        ensure!(
            t.discovery_interval_s > 0 && t.heartbeat_interval_s > 0,
            "tuning intervals must be greater than 0"
        );
        Ok(cfg)
    }

    /// Reads and validates the config file only (no token files). Applies the env overrides
    /// AHB_HA_URL, AHB_HA_TOKEN_FILE and AHB_HA_WS_URL (set by the HA add-on).
    pub fn read(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut cfg = Config::parse(&text)?;
        let env = |k: &str| std::env::var(k).ok();
        cfg.ha.apply_overrides(
            env("AHB_HA_URL").as_deref(),
            env("AHB_HA_TOKEN_FILE").as_deref(),
            env("AHB_HA_WS_URL").as_deref(),
        );
        Ok(cfg)
    }

    /// Names of callers without their own token file.
    pub fn callers_without_token(&self) -> Vec<&str> {
        self.callers
            .iter()
            .filter(|(_, c)| c.token_file.is_none())
            .map(|(n, _)| n.as_str())
            .collect()
    }

    /// Reads the config file and all token files (trimmed).
    pub fn load(path: &Path) -> Result<Config> {
        let mut cfg = Config::read(path)?;
        cfg.ha.token = read_token(&cfg.ha.token_file)?;
        let bridge_token = cfg.ha.token.clone();
        for (name, c) in &mut cfg.callers {
            c.token = match &c.token_file {
                Some(f) => read_token(f).with_context(|| format!("caller {name}"))?,
                None => bridge_token.clone(),
            };
        }
        Ok(cfg)
    }

    pub fn mqtt(&self) -> Result<MqttSettings<'_>> {
        let missing = |f| anyhow::anyhow!("config field `{f}` is required for MQTT");
        Ok(MqttSettings {
            endpoint: self
                .iot_endpoint
                .as_deref()
                .ok_or_else(|| missing("iot_endpoint"))?,
            cert: self.cert.as_deref().ok_or_else(|| missing("cert"))?,
            key: self.key.as_deref().ok_or_else(|| missing("key"))?,
        })
    }
}

fn non_empty(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|v| !v.is_empty())
}

pub fn read_token(path: &Path) -> Result<Secret> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading token file {}", path.display()))?;
    let token = raw.trim();
    ensure!(!token.is_empty(), "token file {} is empty", path.display());
    Ok(Secret(token.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_overrides_apply_and_ignore_empty() {
        let base = "thing = \"t\"\n[ha]\nurl = \"http://h\"\ntoken_file = \"x\"\n";
        let mut cfg = Config::parse(base).unwrap();
        assert_eq!(cfg.ha.ws_url(), "ws://h/api/websocket");
        cfg.ha.apply_overrides(Some(""), Some(" "), None);
        assert_eq!(cfg.ha.url, "http://h");
        assert_eq!(cfg.ha.token_file, PathBuf::from("x"));
        cfg.ha.apply_overrides(
            Some("http://supervisor/core"),
            Some("/run/ha.token"),
            Some("ws://supervisor/core/websocket"),
        );
        assert_eq!(cfg.ha.url, "http://supervisor/core");
        assert_eq!(cfg.ha.token_file, PathBuf::from("/run/ha.token"));
        assert_eq!(cfg.ha.ws_url(), "ws://supervisor/core/websocket");
    }

    #[test]
    fn websocket_url_from_toml() {
        let t = "thing = \"t\"\n[ha]\nurl = \"http://h\"\nwebsocket_url = \"ws://s/core/websocket\"\ntoken_file = \"x\"\n";
        assert_eq!(
            Config::parse(t).unwrap().ha.ws_url(),
            "ws://s/core/websocket"
        );
    }

    #[test]
    fn camera_callers_may_name_linked_accounts() {
        let base = "thing = \"t\"\n[ha]\nurl = \"http://h\"\ntoken_file = \"x\"\n[[cameras]]\nid = \"c\"\nname = \"C\"\nwhep = \"http://w\"\n";
        assert!(Config::parse(&format!("{base}callers = [\"acct-0123456789ab\"]\n")).is_ok());
        assert!(Config::parse(&format!("{base}callers = [\"acct-xyz\"]\n")).is_err());
        assert!(Config::parse(&format!("{base}callers = [\"acct-0123456789AB\"]\n")).is_err());
        assert!(Config::parse(&format!("{base}callers = [\"acct-0123456789a\"]\n")).is_err());
        assert!(Config::parse(&format!("{base}callers = [\"acct-0123456789ab5\"]\n")).is_err());
        assert!(Config::parse(&format!("{base}callers = [\"bob\"]\n")).is_err());
    }

    const MINIMAL: &str = r#"
thing = "home"
[ha]
url = "http://ha.local:8123"
token_file = "/data/ha.token"
"#;

    #[test]
    fn defaults() {
        let c = Config::parse(MINIMAL).unwrap();
        assert_eq!(c.ha.expose_label, "Alexa Skill");
        assert_eq!(c.ha.api, HaApiMode::Http);
        assert!(c.ha.deny.is_empty() && c.callers.is_empty());
        assert!(c.iot_endpoint.is_none());
        assert_eq!(c.tuning.state_debounce_ms, 500);
        assert_eq!(c.tuning.discovery_debounce_ms, 5000);
        assert_eq!(c.tuning.discovery_interval_s, 3600);
        assert_eq!(c.tuning.heartbeat_interval_s, 60);
        assert_eq!(c.tuning.request_max_age_s, 10);
        assert_eq!(c.tuning.ha_timeout_ms, 3500);
        assert!(c.mqtt().is_err());
    }

    #[test]
    fn full() {
        let c = Config::parse(
            r#"
thing = "my-home"
iot_endpoint = "x-ats.iot.eu-west-1.amazonaws.com"
cert = "/c.pem"
key = "/k.pem"
[ha]
url = "https://ha"
token_file = "t"
expose_label = "Alexa"
deny = ["climate.boiler"]
[callers.alice]
token_file = "a"
[callers.bob]
token_file = "b"
labels = ["Bob"]
[tuning]
ha_timeout_ms = 1000
"#,
        )
        .unwrap();
        assert_eq!(c.ha.deny, ["climate.boiler"]);
        assert_eq!(c.callers["alice"].labels, None);
        assert_eq!(c.callers_without_token(), Vec::<&str>::new());
        assert_eq!(
            c.callers["bob"].labels.as_deref(),
            Some(&["Bob".to_string()][..])
        );
        assert_eq!(c.tuning.ha_timeout(), Duration::from_secs(1));
        assert_eq!(c.tuning.heartbeat_interval_s, 60);
        let m = c.mqtt().unwrap();
        assert_eq!(m.endpoint, "x-ats.iot.eu-west-1.amazonaws.com");
    }

    #[test]
    fn api_mode() {
        let ws = MINIMAL.replace("[ha]\n", "[ha]\napi = \"websocket\"\n");
        assert_eq!(Config::parse(&ws).unwrap().ha.api, HaApiMode::Websocket);
        let http = MINIMAL.replace("[ha]\n", "[ha]\napi = \"http\"\n");
        assert_eq!(Config::parse(&http).unwrap().ha.api, HaApiMode::Http);
        for bad in ["rest", "WebSocket", ""] {
            let c = MINIMAL.replace("[ha]\n", &format!("[ha]\napi = \"{bad}\"\n"));
            assert!(Config::parse(&c).is_err(), "{bad}");
        }
    }

    #[test]
    fn caller_token_file_is_optional() {
        let c = Config::parse(&format!("{MINIMAL}\n[callers.x]\nlabels = [\"A\"]\n")).unwrap();
        assert!(c.callers["x"].token_file.is_none());
        assert_eq!(c.callers_without_token(), ["x"]);
    }

    #[test]
    fn rejects_invalid() {
        for bad in [
            MINIMAL.replace("home", "Kal_Net"),
            MINIMAL.replace("http://", "ftp://"),
            format!("{MINIMAL}\n[tuning]\nbogus = 1"),
            format!("{MINIMAL}\n[tuning]\nheartbeat_interval_s = 0"),
            MINIMAL.replace("thing = \"home\"", ""),
        ] {
            assert!(Config::parse(&bad).is_err(), "{bad}");
        }
    }

    const CAM: &str = r#"
[callers.alice]
[[cameras]]
id = "gardencam"
name = "Gardencam"
whep = "http://192.168.1.8:8889/s3cret/garden/whep"
"#;

    #[test]
    fn cameras_parse_with_defaults() {
        let c = Config::parse(&format!("{MINIMAL}{CAM}")).unwrap();
        let cam = &c.cameras[0];
        assert_eq!(cam.endpoint_id(), "camera#gardencam");
        assert_eq!(cam.description(), "Camera via aws-hass-bridge");
        assert!(cam.ice_hosts.is_empty() && !cam.two_way_audio);
        assert!(cam.allows("anyone"));
        // the URL never shows up in Debug output
        assert!(!format!("{c:?}").contains("s3cret"));
        assert!(Config::parse(MINIMAL).unwrap().cameras.is_empty());
    }

    #[test]
    fn cameras_full() {
        let c = Config::parse(&format!(
            "{MINIMAL}{CAM}description = \"Garten\"\ncallers = [\"alice\"]\nice_hosts = [\"10.0.0.1\"]\ntwo_way_audio = true\n"
        ))
        .unwrap();
        let cam = &c.cameras[0];
        assert_eq!(cam.description(), "Garten");
        assert!(cam.allows("alice") && !cam.allows("bob"));
        assert_eq!(cam.ice_hosts, ["10.0.0.1"]);
        assert!(cam.two_way_audio);
    }

    #[test]
    fn rejects_invalid_cameras() {
        for bad in [
            CAM.replace("gardencam", "Garden-Cam"),
            CAM.replace("gardencam", ""),
            CAM.replace("http://", "rtsp://"),
            CAM.replace("Gardencam", " "),
            format!("{CAM}callers = [\"nobody\"]\n"),
            format!("{CAM}ice_hosts = [\"fe80::1\"]\n"),
            format!("{CAM}bogus = 1\n"),
            format!("{CAM}[[cameras]]\nid = \"gardencam\"\nname = \"x\"\nwhep = \"http://h/w\"\n"),
        ] {
            assert!(Config::parse(&format!("{MINIMAL}{bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn camera_source_ha() {
        let ha = "[ha]\nurl = \"http://h\"\ntoken_file = \"x\"\napi = \"websocket\"\n";
        let cam = "[[cameras]]\nid = \"g\"\nname = \"G\"\nha_entity = \"camera.garden\"\n";
        let c = Config::parse(&format!("thing = \"t\"\n{ha}{cam}")).unwrap();
        assert!(matches!(
            c.cameras[0].source(),
            Some(CameraSource::Ha("camera.garden"))
        ));
        let c = Config::parse(&format!("{MINIMAL}{CAM}")).unwrap();
        assert!(matches!(
            c.cameras[0].source(),
            Some(CameraSource::Whep(..))
        ));
        // whep + ha_entity is still whep (ha_entity only attaches)
        let c = Config::parse(&format!("{MINIMAL}{CAM}ha_entity = \"camera.x\"\n")).unwrap();
        assert!(matches!(
            c.cameras[0].source(),
            Some(CameraSource::Whep(..))
        ));
        for bad in [
            format!("thing = \"t\"\n{ha}[[cameras]]\nid = \"g\"\nname = \"G\"\n"),
            format!("thing = \"t\"\n{ha}{cam}whep_auth = \"u:hunter2\"\n"),
            format!(
                "thing = \"t\"\n{ha}[[cameras]]\nid = \"g\"\nname = \"G\"\nha_entity = \"light.x\"\n"
            ),
            // REST mode
            format!("thing = \"t\"\n[ha]\nurl = \"http://h\"\ntoken_file = \"x\"\n{cam}"),
        ] {
            let e = Config::parse(&bad).unwrap_err();
            assert!(!format!("{e:#}").contains("hunter2"));
        }
    }

    #[test]
    fn camera_whep_auth() {
        let c = Config::parse(&format!("{MINIMAL}{CAM}whep_auth = \"u:hunter2\"\n")).unwrap();
        assert_eq!(
            c.cameras[0].whep_auth.as_ref().unwrap().expose(),
            "u:hunter2"
        );
        assert!(!format!("{c:?}").contains("hunter2"));
        let c = Config::parse(&format!("{MINIMAL}{CAM}")).unwrap();
        assert!(c.cameras[0].whep_auth.is_none());
        for bad in ["nocolon", ":pw", ""] {
            let e = Config::parse(&format!("{MINIMAL}{CAM}whep_auth = \"{bad}\"\n")).unwrap_err();
            let msg = format!("{e:#}");
            assert!(
                msg.contains("gardencam") && msg.contains("whep_auth"),
                "{msg}"
            );
            assert!(!msg.contains("nocolon") && !msg.contains(":pw"), "{msg}");
        }
    }

    #[test]
    fn secret_is_redacted() {
        assert_eq!(format!("{:?}", Secret("abc".into())), "Secret(***)");
    }
}
