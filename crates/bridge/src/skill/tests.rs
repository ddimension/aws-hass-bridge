//! Tests with a fake SMAPI / LWA behind the `Http` trait and the fake AWS of `aws::tests`.

use super::smapi::{Http, Req, Resp};
use super::*;
use crate::aws::provision::Setup;
use crate::aws::tests::{Env, Fake, applied, env};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const SECRET: &str = "lwa-secret-value-123";
const EVENT_SECRET: &str = "event-secret-value-456";

#[derive(Clone, Debug)]
struct Logged {
    method: String,
    url: String,
    auth: bool,
    body: Vec<u8>,
}

struct Route {
    method: &'static str,
    /// substring of the URL
    url: &'static str,
    answers: VecDeque<Resp>,
}

#[derive(Default)]
struct Inner {
    routes: Vec<Route>,
    log: Vec<Logged>,
}

/// `$suffix` matches the end of the URL, anything else a substring.
fn matches(url: &str, pat: &str) -> bool {
    match pat.strip_prefix('$') {
        Some(end) => url.ends_with(end),
        None => url.contains(pat),
    }
}

#[derive(Clone, Default)]
struct FakeHttp(Arc<Mutex<Inner>>);

fn resp(status: u16, body: Value) -> Resp {
    Resp {
        status,
        headers: vec![],
        body: body.to_string().into_bytes(),
    }
}

impl Http for FakeHttp {
    async fn send(&self, req: Req) -> Result<Resp, String> {
        let mut i = self.0.lock().unwrap();
        i.log.push(Logged {
            method: req.method.into(),
            url: req.url.clone(),
            auth: req.headers.iter().any(|(k, _)| k == "authorization"),
            body: req.body.clone(),
        });
        // longest matching URL pattern first
        let idx = i
            .routes
            .iter()
            .enumerate()
            .filter(|(_, r)| r.method == req.method && matches(&req.url, r.url))
            .max_by_key(|(_, r)| {
                if r.url.starts_with('$') {
                    1000
                } else {
                    r.url.len()
                }
            })
            .map(|(n, _)| n);
        let Some(n) = idx else {
            return Err(format!("unrouted {} {}", req.method, req.url));
        };
        let r = &mut i.routes[n];
        let a = if r.answers.len() > 1 {
            r.answers.pop_front().unwrap()
        } else {
            let a = r.answers.front().unwrap();
            Resp {
                status: a.status,
                headers: a.headers.clone(),
                body: a.body.clone(),
            }
        };
        Ok(a)
    }
    async fn sleep(&self, _d: std::time::Duration) {}
}

impl FakeHttp {
    fn route(&self, method: &'static str, url: &'static str, answers: Vec<Resp>) -> &Self {
        let mut i = self.0.lock().unwrap();
        i.routes.retain(|r| !(r.method == method && r.url == url));
        i.routes.push(Route {
            method,
            url,
            answers: answers.into(),
        });
        self
    }
    fn log(&self) -> Vec<Logged> {
        self.0.lock().unwrap().log.clone()
    }
    fn count(&self, method: &str, url: &str) -> usize {
        self.log()
            .iter()
            .filter(|l| l.method == method && l.url.contains(url))
            .count()
    }
    fn find(&self, method: &str, url: &str) -> Logged {
        self.log()
            .into_iter()
            .find(|l| l.method == method && l.url.contains(url))
            .unwrap_or_else(|| panic!("no {method} {url}"))
    }

    /// Everything a successful run needs.
    fn happy() -> FakeHttp {
        let h = FakeHttp::default();
        h.route(
            "GET",
            "/stages/development/manifest",
            vec![resp(200, json!({"manifest": {}}))],
        );
        h.route(
            "POST",
            "api.amazon.com/auth/o2/token",
            vec![resp(
                200,
                json!({"access_token": "Atza|access", "refresh_token": "Atzr|new"}),
            )],
        );
        h.route(
            "GET",
            "/v1/skills?vendorId",
            vec![resp(200, json!({"skills": []}))],
        );
        h.route(
            "GET",
            "/v1/vendors",
            vec![resp(
                200,
                json!({"vendors": [{"id": "M123", "name": "me"}]}),
            )],
        );
        h.route(
            "POST",
            "$/v1/skills",
            vec![resp(202, json!({"skillId": "amzn1.ask.skill.new-1"}))],
        );
        h.route(
            "GET",
            "/status?resource=manifest",
            vec![
                resp(
                    200,
                    json!({"manifest": {"lastUpdateRequest": {"status": "IN_PROGRESS"}}}),
                ),
                resp(
                    200,
                    json!({"manifest": {"lastUpdateRequest": {"status": "SUCCEEDED"}}}),
                ),
            ],
        );
        h.route(
            "POST",
            "/v1/skills/uploads",
            vec![resp(
                200,
                json!({"uploadUrl": "https://s3.example/upload?X-Amz-Signature=sig"}),
            )],
        );
        h.route("PUT", "s3.example/upload", vec![resp(200, json!({}))]);
        h.route(
            "POST",
            "/imports",
            vec![Resp {
                status: 202,
                headers: vec![("location".into(), "/v1/skills/imports/i1".into())],
                body: vec![],
            }],
        );
        h.route(
            "GET",
            "/v1/skills/imports/i1",
            vec![
                resp(200, json!({"status": "IN_PROGRESS"})),
                resp(200, json!({"status": "SUCCEEDED"})),
            ],
        );
        h.route(
            "GET",
            "/credentials",
            vec![resp(
                200,
                json!({"skillMessagingCredentials": {"clientId": "amzn1.application-oa2-client.ev", "clientSecret": EVENT_SECRET}}),
            )],
        );
        h.route("PUT", "accountLinkingClient", vec![resp(204, json!(null))]);
        h
    }
}

/// Applied AWS setup with the LWA values the `login` step stores.
async fn ready(name: &str) -> (Fake, Env, Setup<Fake>) {
    let e = env(name);
    let f = Fake::for_env(&e);
    let s = applied(&f, &e).await;
    f.put_param(
        "/ahb/test-home/lwa_client_id",
        "amzn1.application-oa2-client.x",
    );
    f.put_param("/ahb/test-home/lwa_client_secret", SECRET);
    f.put_param("/ahb/test-home/smapi_refresh_token", "Atzr|refresh");
    (f, e, s)
}

fn params() -> ApplyParams {
    ApplyParams::new("Home Assistant")
}

fn body_json(l: &Logged) -> Value {
    serde_json::from_slice(&l.body).unwrap()
}

// ------------------------------------------------------------------------------------ zip

#[test]
fn crc32_check_value() {
    assert_eq!(package::crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(package::crc32(b""), 0);
}

#[test]
fn zip_headers_and_python_readback() {
    let z = package::zip_stored(&[("d/", b""), ("d/a.txt", b"123456789")]);
    assert_eq!(&z[..4], b"PK\x03\x04");
    assert_eq!(&z[z.len() - 22..z.len() - 18], b"PK\x05\x06");
    // CRC of the file entry sits at offset 14 of its local header
    let off = 30 + 2; // first entry: header + "d/"
    assert_eq!(&z[off + 14..off + 18], &0xCBF4_3926u32.to_le_bytes());
    let dir = crate::aws::tests::test_dir("skill-zip");
    let path = dir.join("p.zip");
    let pkg = package::skill_package(&manifest(&params(), "arn:x", Some(("a", "b"))));
    std::fs::write(&path, &pkg).unwrap();
    let Ok(out) = std::process::Command::new("python3")
        .args(["-I", "-c", PY_CHECK])
        .arg(&path)
        .output()
    else {
        return; // no python3: the header checks above have to do
    };
    assert!(
        out.status.success(),
        "python readback: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
}

const PY_CHECK: &str = r#"
import sys, zipfile, json
z = zipfile.ZipFile(sys.argv[1])
assert z.testzip() is None
names = z.namelist()
for n in ("skill-package/skill.json", "skill-package/assets/images/icon-108.png", "skill-package/assets/images/icon-512.png"):
    assert n in names, n
assert json.loads(z.read("skill-package/skill.json"))["manifest"]["manifestVersion"] == "1.0"
assert z.read("skill-package/assets/images/icon-108.png")[:4] == b"\x89PNG"
print("ok")
"#;

// ------------------------------------------------------------------------------------ manifest

#[test]
fn manifest_mirrors_the_template() {
    let mut p = params();
    let m = manifest(
        &p,
        "arn:aws:lambda:eu-west-1:1:function:ahb-x:live",
        Some(("s", "l")),
    );
    let m = &m["manifest"];
    assert_eq!(m["publishingInformation"]["category"], "SMART_HOME");
    assert_eq!(m["publishingInformation"]["isAvailableWorldwide"], false);
    assert_eq!(
        m["publishingInformation"]["distributionCountries"],
        json!(["DE"])
    );
    let loc = &m["publishingInformation"]["locales"]["de-DE"];
    assert_eq!(loc["name"], "Home Assistant");
    assert_eq!(
        loc["examplePhrases"],
        json!(["Alexa, schalte die Klimaanlage ein"])
    );
    assert_eq!(loc["smallIconUri"], "s");
    assert_eq!(m["apis"]["smartHome"]["protocolVersion"], "3");
    assert_eq!(
        m["apis"]["smartHome"]["endpoint"]["uri"],
        m["apis"]["smartHome"]["regions"]["EU"]["endpoint"]["uri"]
    );
    assert_eq!(m["permissions"][0]["name"], "alexa::async_event:write");
    assert_eq!(m["privacyAndCompliance"]["locales"], json!({}));
    p.privacy_url = Some("https://example.org/privacy".into());
    let m = manifest(&p, "arn", Some(("s", "l")));
    assert_eq!(
        m["manifest"]["privacyAndCompliance"]["locales"]["de-DE"]["privacyPolicyUrl"],
        "https://example.org/privacy"
    );
}

// ------------------------------------------------------------------------------------ apply

#[tokio::test]
async fn create_new_skill() {
    let (f, e, mut s) = ready("skill-new").await;
    let h = FakeHttp::happy();
    apply(&mut s, &h, &params()).await.unwrap();

    // created once, with vendor and manifest
    let create = h
        .log()
        .into_iter()
        .find(|l| l.method == "POST" && l.url.ends_with("/v1/skills"))
        .unwrap();
    let b = body_json(&create);
    assert_eq!(b["vendorId"], "M123");
    assert_eq!(
        b["manifest"]["apis"]["smartHome"]["endpoint"]["uri"]
            .as_str()
            .unwrap()
            .split(':')
            .next(),
        Some("arn")
    );
    // state has the id, Lambda permission was granted for it
    assert_eq!(s.skill_id().as_deref(), Some("amzn1.ask.skill.new-1"));
    assert_eq!(f.lambda_permissions(), 1);
    // the temporary permission without skill id existed for the create and is gone again
    assert_eq!(f.permission_adds("AlexaSmartHomeBootstrap"), 1);
    assert!(!f.has_permission("AlexaSmartHomeBootstrap"));
    assert!(f.has_permission("AlexaSmartHome"));
    let st = std::fs::read_to_string(&e.state).unwrap();
    assert!(st.contains("amzn1.ask.skill.new-1"));
    // the package: uploaded without Authorization, imported by location
    let put = h.find("PUT", "s3.example/upload");
    assert!(!put.auth);
    assert_eq!(&put.body[..2], b"PK");
    assert!(
        put.body
            .windows(b"skill-package/skill.json".len())
            .any(|w| w == b"skill-package/skill.json")
    );
    let imp = h.find("POST", "/imports");
    assert!(imp.auth);
    assert_eq!(
        body_json(&imp)["location"],
        "https://s3.example/upload?X-Amz-Signature=sig"
    );
    // the import status link was a path: it was resolved against the API base
    assert!(
        h.find("GET", "/v1/skills/imports/i1")
            .url
            .starts_with(smapi::BASE)
    );
    // messaging credentials went to SSM
    assert_eq!(
        f.param("/ahb/test-home/event_client_id").as_deref(),
        Some("amzn1.application-oa2-client.ev")
    );
    assert_eq!(
        f.param("/ahb/test-home/event_client_secret").as_deref(),
        Some(EVENT_SECRET)
    );
    // account linking
    let l = body_json(&h.find("PUT", "accountLinkingClient"));
    let r = &l["accountLinkingRequest"];
    assert_eq!(r["clientSecret"], SECRET);
    assert_eq!(r["clientId"], "amzn1.application-oa2-client.x");
    assert_eq!(r["scopes"], json!(["profile:user_id"]));
    assert_eq!(r["accessTokenScheme"], "HTTP_BASIC");
    assert_eq!(r["type"], "AUTH_CODE");
    // no beta test requested
    assert_eq!(h.count("POST", "betaTest"), 0);
}

#[tokio::test]
async fn rerun_reuses_the_skill() {
    let (f, _e, mut s) = ready("skill-rerun").await;
    s.set_skill_id(Some("amzn1.ask.skill.old-9")).unwrap();
    let h = FakeHttp::happy();
    apply(&mut s, &h, &params()).await.unwrap();
    assert!(
        !h.log()
            .iter()
            .any(|l| l.method == "POST" && l.url.ends_with("/v1/skills"))
    );
    assert_eq!(h.count("GET", "/v1/vendors"), 0);
    assert!(
        h.log()
            .iter()
            .any(|l| l.url.contains("amzn1.ask.skill.old-9/imports"))
    );
    assert_eq!(s.skill_id().as_deref(), Some("amzn1.ask.skill.old-9"));
    assert_eq!(f.lambda_permissions(), 1);
}

#[tokio::test]
async fn skill_id_is_saved_before_later_failures() {
    let (_f, e, mut s) = ready("skill-early-save").await;
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "/status?resource=manifest",
        vec![resp(
            200,
            json!({"manifest": {"lastUpdateRequest": {"status": "FAILED", "errors": [{"message": "bad endpoint"}]}}}),
        )],
    );
    let err = apply(&mut s, &h, &params()).await.unwrap_err();
    assert!(format!("{err:#}").contains("bad endpoint"));
    assert!(
        std::fs::read_to_string(&e.state)
            .unwrap()
            .contains("amzn1.ask.skill.new-1")
    );
}

#[tokio::test]
async fn import_failure_shows_messages() {
    let (_f, _e, mut s) = ready("skill-import-failed").await;
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "/v1/skills/imports/i1",
        vec![resp(
            200,
            json!({"status": "FAILED", "skill": {"resources": [{"errors": [{"message": "icon too small"}]}]}, "errors": [{"message": "invalid manifest"}]}),
        )],
    );
    let err = format!("{:#}", apply(&mut s, &h, &params()).await.unwrap_err());
    assert!(err.contains("FAILED"), "{err}");
    assert!(err.contains("icon too small"), "{err}");
    assert!(err.contains("invalid manifest"), "{err}");
    // nothing after the failed import ran
    assert_eq!(h.count("GET", "/credentials"), 0);
    assert_eq!(h.count("PUT", "accountLinkingClient"), 0);
}

#[tokio::test]
async fn vendor_selection() {
    let (_f, _e, mut s) = ready("skill-vendor").await;
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "/v1/vendors",
        vec![resp(200, json!({"vendors": [{"id": "MA"}, {"id": "MB"}]}))],
    );
    let err = format!("{:#}", apply(&mut s, &h, &params()).await.unwrap_err());
    assert!(err.contains("MA") && err.contains("MB"), "{err}");
    assert_eq!(s.skill_id(), None);
    assert_eq!(h.count("POST", "/v1/skills/uploads"), 0);

    // explicit vendor id: no vendor list call
    let h = FakeHttp::happy();
    let mut p = params();
    p.vendor_id = Some("MB".into());
    apply(&mut s, &h, &p).await.unwrap();
    assert_eq!(h.count("GET", "/v1/vendors"), 0);
    let create = h
        .log()
        .into_iter()
        .find(|l| l.method == "POST" && l.url.ends_with("/v1/skills"))
        .unwrap();
    assert_eq!(body_json(&create)["vendorId"], "MB");
}

#[tokio::test]
async fn no_vendor_is_an_error() {
    let (_f, _e, mut s) = ready("skill-no-vendor").await;
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "/v1/vendors",
        vec![resp(200, json!({"vendors": []}))],
    );
    assert!(apply(&mut s, &h, &params()).await.is_err());
}

#[tokio::test]
async fn beta_testers_add_only_missing_and_handle_409_400() {
    let (_f, _e, mut s) = ready("skill-beta").await;
    let h = FakeHttp::happy();
    h.route("POST", "$/betaTest", vec![resp(409, json!({}))]);
    h.route(
        "GET",
        "/betaTest/testers",
        vec![resp(
            200,
            json!({"testers": [{"emailId": "old@example.org"}]}),
        )],
    );
    h.route("POST", "/testers/add", vec![resp(204, json!(null))]);
    h.route(
        "POST",
        "/betaTest/start",
        vec![resp(
            400,
            json!({"message": "invalid", "violations": [{"message": "privacy policy missing"}]}),
        )],
    );
    let mut p = params();
    p.beta_testers = vec![
        "old@example.org".into(),
        "new@example.org".into(),
        "NEW@example.org".into(),
        String::new(),
    ];
    // 409 on create and 400 on start are not errors
    apply(&mut s, &h, &p).await.unwrap();
    let add = body_json(&h.find("POST", "/testers/add"));
    assert_eq!(add, json!({"testers": [{"emailId": "new@example.org"}]}));
    assert_eq!(h.count("POST", "/betaTest/start"), 1);

    // all invited already: no add call; start 409 is fine
    let h = FakeHttp::happy();
    h.route("POST", "$/betaTest", vec![resp(201, json!({}))]);
    h.route(
        "GET",
        "/betaTest/testers",
        vec![resp(
            200,
            json!({"testers": [{"emailId": "a@example.org"}]}),
        )],
    );
    h.route("POST", "/betaTest/start", vec![resp(409, json!({}))]);
    p.beta_testers = vec!["a@example.org".into()];
    apply(&mut s, &h, &p).await.unwrap();
    assert_eq!(h.count("POST", "/testers/add"), 0);

    // another status on start is an error
    h.route("POST", "/betaTest/start", vec![resp(403, json!({}))]);
    assert!(apply(&mut s, &h, &p).await.is_err());
}

#[tokio::test]
async fn secrets_do_not_leak_into_errors() {
    let (_f, _e, mut s) = ready("skill-leak").await;
    let h = FakeHttp::happy();
    h.route(
        "PUT",
        "accountLinkingClient",
        vec![resp(400, json!({"message": "invalid client"}))],
    );
    let err = format!("{:#}", apply(&mut s, &h, &params()).await.unwrap_err());
    assert!(err.contains("invalid client"));
    for secret in [SECRET, EVENT_SECRET, "Atza|access", "Atzr|refresh"] {
        assert!(!err.contains(secret));
    }
    let req = Req {
        method: "PUT",
        url: "https://s3.example/x?X-Amz-Signature=sig".into(),
        headers: vec![("authorization".into(), "Atza|access".into())],
        body: SECRET.into(),
    };
    let dbg = format!("{req:?}");
    assert!(!dbg.contains("Atza") && !dbg.contains(SECRET) && !dbg.contains("sig"));
}

#[tokio::test]
async fn retries_throttling_then_succeeds() {
    let (_f, _e, mut s) = ready("skill-retry").await;
    s.set_skill_id(Some("amzn1.ask.skill.old-9")).unwrap();
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "/credentials",
        vec![
            resp(429, json!({})),
            resp(503, json!({})),
            resp(
                200,
                json!({"skillMessagingCredentials": {"clientId": "c", "clientSecret": "s"}}),
            ),
        ],
    );
    apply(&mut s, &h, &params()).await.unwrap();
    assert_eq!(h.count("GET", "/credentials"), 3);
}

#[tokio::test]
async fn missing_login_is_explained() {
    let e = env("skill-nologin");
    let f = Fake::for_env(&e);
    let mut s = applied(&f, &e).await;
    f.put_param("/ahb/test-home/lwa_client_id", "id");
    let err = format!(
        "{:#}",
        apply(&mut s, &FakeHttp::happy(), &params())
            .await
            .unwrap_err()
    );
    assert!(err.contains("skill login"), "{err}");
}

// ------------------------------------------------------------------------------------ status / delete

#[tokio::test]
async fn status_reports_read_only() {
    let (_f, _e, mut s) = ready("skill-status").await;
    assert_eq!(status(&s, &FakeHttp::happy()).await.unwrap(), 1); // no skill yet
    s.set_skill_id(Some("amzn1.ask.skill.old-9")).unwrap();
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "accountLinkingClient",
        vec![resp(
            200,
            json!({"accountLinkingResponse": {"clientId": "x"}}),
        )],
    );
    h.route(
        "GET",
        "$/betaTest",
        vec![resp(200, json!({"status": "IN_PROGRESS"}))],
    );
    h.route(
        "GET",
        "/status?resource=manifest",
        vec![resp(
            200,
            json!({"manifest": {"lastUpdateRequest": {"status": "SUCCEEDED"}}}),
        )],
    );
    assert_eq!(status(&s, &h).await.unwrap(), 0);
    assert!(
        h.log()
            .iter()
            .all(|l| l.method != "PUT" && l.method != "DELETE")
    );
    // account linking missing is a problem
    h.route("GET", "accountLinkingClient", vec![resp(404, json!({}))]);
    assert_eq!(status(&s, &h).await.unwrap(), 1);
}

/// 2026-12-24T12:00:00Z
const NOW: i64 = 1_798_113_600;

async fn status_with_beta(
    name: &str,
    beta: Value,
    prep: impl FnOnce(&Fake),
    bootstrap: bool,
) -> (usize, Vec<String>) {
    let (f, _e, mut s) = ready(name).await;
    s.set_skill_id(Some("amzn1.ask.skill.old-9")).unwrap();
    if bootstrap {
        s.grant_bootstrap().await.unwrap();
    }
    prep(&f);
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "accountLinkingClient",
        vec![resp(
            200,
            json!({"accountLinkingResponse": {"clientId": "x"}}),
        )],
    );
    h.route("GET", "$/betaTest", vec![resp(200, beta)]);
    h.route(
        "GET",
        "/status?resource=manifest",
        vec![resp(
            200,
            json!({"manifest": {"lastUpdateRequest": {"status": "SUCCEEDED"}}}),
        )],
    );
    status_at(&s, &h, NOW).await.unwrap()
}

#[test]
fn iso_dates_parse() {
    assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_iso("2026-12-24T12:00:00.000Z"), Some(NOW));
    assert_eq!(parse_iso("2026-12-24T14:00:00+02:00"), Some(NOW));
    assert_eq!(parse_iso("2026-12-24"), Some(NOW - 12 * 3600));
    assert_eq!(parse_iso("garbage"), None);
    for bad in [
        "2026-12-24T99999999999999999:00",
        "2026-12-24T00:00:inf",
        "2026-12-24T00:00:NaN",
        "2026-12-24T24:00:00Z",
        "2026-12-24T00:00:00+99:00",
        "99999999999999-01-01",
    ] {
        assert_eq!(parse_iso(bad), None, "{bad}");
    }
}

#[test]
fn beta_warning_uses_exact_time_left() {
    // 13 days 12 hours left: under 14 days, so it warns (rounded up in the text)
    let w = beta_expiry_warning("2027-01-07T00:00:00Z", NOW).unwrap();
    assert!(w.contains("expires in 14 days"), "{w}");
    assert_eq!(beta_expiry_warning("2027-01-08T00:00:00Z", NOW), None);
    let w = beta_expiry_warning("2026-12-25T00:00:00Z", NOW).unwrap();
    assert!(w.contains("expires in 1 day ("), "{w}");
}

#[tokio::test]
async fn status_warns_about_leftover_bootstrap_permission() {
    let ok = json!({"status": "IN_PROGRESS", "expiryDate": "2027-06-01T00:00:00Z"});
    let (bad, w) = status_with_beta("st-boot-1", ok.clone(), |_| {}, true).await;
    assert_eq!(bad, 0);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("AlexaSmartHomeBootstrap"), "{w:?}");
    // no permission at all: the function has no policy (404)
    let (bad, w) = status_with_beta("st-boot-2", ok.clone(), |_| {}, false).await;
    assert_eq!((bad, w.len()), (0, 0), "{w:?}");
    // an unreadable policy is a warning, not a failure
    let (bad, w) = status_with_beta("st-boot-3", ok, |f| f.fail_policy_read(), false).await;
    assert_eq!(bad, 0);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("could not read the Lambda policy"), "{w:?}");
}

#[tokio::test]
async fn status_warns_when_the_beta_test_runs_out() {
    let beta = |d: &str| json!({"status": "IN_PROGRESS", "expiryDate": d});
    let (_, w) = status_with_beta("st-beta-1", beta("2026-12-29T12:00:00Z"), |_| {}, false).await;
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("expires in 5 days (2026-12-29)"), "{w:?}");
    let (_, w) = status_with_beta("st-beta-2", beta("2027-01-23T12:00:00Z"), |_| {}, false).await;
    assert!(w.is_empty(), "{w:?}");
    let (bad, w) = status_with_beta("st-beta-3", beta("2026-12-20T12:00:00Z"), |_| {}, false).await;
    assert_eq!(bad, 0);
    assert_eq!(w, vec!["WARNING: beta test expired on 2026-12-20"]);
}

#[tokio::test]
async fn delete_needs_yes_and_clears_the_state() {
    let (_f, _e, mut s) = ready("skill-delete").await;
    s.set_skill_id(Some("amzn1.ask.skill.old-9")).unwrap();
    let h = FakeHttp::happy();
    h.route("DELETE", "/v1/skills/", vec![resp(204, json!(null))]);
    delete(&mut s, &h, false).await.unwrap();
    assert!(h.log().is_empty());
    assert!(s.skill_id().is_some());
    delete(&mut s, &h, true).await.unwrap();
    assert_eq!(h.count("DELETE", "amzn1.ask.skill.old-9"), 1);
    assert_eq!(s.skill_id(), None);
    // nothing to delete any more
    delete(&mut s, &h, true).await.unwrap();
    assert_eq!(h.count("DELETE", "/v1/skills/"), 1);
}

// ------------------------------------------------------------------------------------ login

#[test]
fn login_url_format() {
    let u = lwa::login_url(
        "amzn1.application-oa2-client.x",
        "https://localhost/ahb-setup",
        "st1",
    );
    assert_eq!(
        u,
        "https://www.amazon.com/ap/oa?client_id=amzn1.application-oa2-client.x\
         &scope=alexa%3A%3Aask%3Askills%3Areadwrite%20alexa%3A%3Aask%3Amodels%3Areadwrite%20alexa%3A%3Aask%3Askills%3Atest\
         &response_type=code&redirect_uri=https%3A%2F%2Flocalhost%2Fahb-setup&state=st1"
    );
}

#[test]
fn redirect_parsing() {
    let u = "https://localhost/ahb-setup?code=ANcode%2B1&scope=x&state=abc#frag";
    assert_eq!(lwa::code_from_redirect(u, "abc").unwrap(), "ANcode+1");
    assert!(lwa::code_from_redirect(u, "other").is_err());
    assert!(lwa::code_from_redirect("https://localhost/x", "abc").is_err());
    let e = lwa::code_from_redirect(
        "https://localhost/x?error=access_denied&error_description=User+said+no&state=abc",
        "abc",
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("access_denied") && e.contains("User said no"));
}

#[tokio::test]
async fn login_stores_the_refresh_token() {
    let (f, e, mut s) = ready("skill-login").await;
    let url = login_url(
        &e.state,
        "amzn1.application-oa2-client.x",
        "https://localhost/ahb-setup",
    )
    .unwrap();
    let file = login_file(&e.state);
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions())
            & 0o777,
        0o600
    );
    let state = url.rsplit("state=").next().unwrap().to_string();
    assert_eq!(state.len(), 32);
    let h = FakeHttp::happy();
    let redirect = format!("https://localhost/ahb-setup?code=AUTHCODE&state={state}");
    login(
        &mut s,
        &h,
        &e.state,
        Some("amzn1.application-oa2-client.x"),
        Secret::new("clientsecret"),
        "https://localhost/ahb-setup",
        &redirect,
    )
    .await
    .unwrap();
    let body = String::from_utf8(h.find("POST", "auth/o2/token").body).unwrap();
    assert!(body.contains("grant_type=authorization_code"));
    assert!(body.contains("code=AUTHCODE"));
    assert!(body.contains("client_secret=clientsecret"));
    assert!(body.contains("redirect_uri=https%3A%2F%2Flocalhost%2Fahb-setup"));
    assert_eq!(
        f.param("/ahb/test-home/smapi_refresh_token").as_deref(),
        Some("Atzr|new")
    );
    assert_eq!(
        f.param("/ahb/test-home/lwa_client_secret").as_deref(),
        Some("clientsecret")
    );
    assert!(f.param("/ahb/test-home/event_client_id").is_none());
    assert!(!file.exists());
}

#[tokio::test]
async fn login_rejects_a_wrong_state() {
    let (f, e, mut s) = ready("skill-login-bad").await;
    login_url(
        &e.state,
        "amzn1.application-oa2-client.x",
        "https://localhost/ahb-setup",
    )
    .unwrap();
    let h = FakeHttp::happy();
    let err = login(
        &mut s,
        &h,
        &e.state,
        Some("amzn1.application-oa2-client.x"),
        Secret::new("clientsecret"),
        "https://localhost/ahb-setup",
        "https://localhost/ahb-setup?code=AUTHCODE&state=forged",
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("state"));
    assert!(h.log().is_empty());
    assert_eq!(
        f.param("/ahb/test-home/smapi_refresh_token").as_deref(),
        Some("Atzr|refresh")
    );
    // the state check does not burn the file; without it there is none
    assert!(login_file(&e.state).exists());
    let _ = std::fs::remove_file(login_file(&e.state));
    assert!(
        login(
            &mut s,
            &h,
            &e.state,
            Some("amzn1.application-oa2-client.x"),
            Secret::new("x"),
            "u",
            "https://l/?code=c&state=s"
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn lwa_error_shows_only_error_fields() {
    let (_f, e, mut s) = ready("skill-login-lwa-error").await;
    let url = login_url(
        &e.state,
        "amzn1.application-oa2-client.x",
        "https://localhost/ahb-setup",
    )
    .unwrap();
    let state = url.rsplit("state=").next().unwrap().to_string();
    let h = FakeHttp::happy();
    h.route(
        "POST",
        "api.amazon.com/auth/o2/token",
        vec![resp(
            400,
            json!({"error": "invalid_grant", "error_description": "code expired", "client_secret": "echoed-secret"}),
        )],
    );
    let err = format!(
        "{:#}",
        login(
            &mut s,
            &h,
            &e.state,
            Some("amzn1.application-oa2-client.x"),
            Secret::new("echoed-secret"),
            "https://localhost/ahb-setup",
            &format!("https://localhost/ahb-setup?code=C&state={state}"),
        )
        .await
        .unwrap_err()
    );
    assert!(err.contains("invalid_grant") && err.contains("code expired"));
    assert!(!err.contains("echoed-secret"));
    assert!(!login_file(&e.state).exists()); // single use once the state matched
}

#[tokio::test]
async fn login_client_id_mismatch_and_default() {
    let (f, e, mut s) = ready("skill-login-id").await;
    let url = login_url(&e.state, "amzn1.application-oa2-client.x", "u").unwrap();
    let state = url.rsplit("state=").next().unwrap().to_string();
    let redirect = format!("https://localhost/x?code=C&state={state}");
    let h = FakeHttp::happy();
    let err = login(
        &mut s,
        &h,
        &e.state,
        Some("amzn1.application-oa2-client.other"),
        Secret::new("cs"),
        "u",
        &redirect,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("differs"));
    assert!(h.log().is_empty());
    assert!(login_file(&e.state).exists());
    // no --client-id: taken from SSM
    login(
        &mut s,
        &h,
        &e.state,
        None,
        Secret::new("cs"),
        "u",
        &redirect,
    )
    .await
    .unwrap();
    let body = String::from_utf8(h.find("POST", "auth/o2/token").body).unwrap();
    assert!(body.contains("client_id=amzn1.application-oa2-client.x"));
    assert!(f.param("/ahb/test-home/smapi_refresh_token").as_deref() == Some("Atzr|new"));
}

#[test]
fn endpoint_region_mapping() {
    let arn = |r: &str| format!("arn:aws:lambda:{r}:1:function:ahb-x:live");
    assert_eq!(endpoint_region(&arn("eu-west-1")), Some("EU"));
    assert_eq!(endpoint_region(&arn("eu-central-1")), Some("EU"));
    assert_eq!(endpoint_region(&arn("us-east-1")), Some("NA"));
    assert_eq!(endpoint_region(&arn("us-west-2")), Some("FE"));
    assert_eq!(endpoint_region(&arn("ap-southeast-2")), None);
    assert_eq!(endpoint_region("garbage"), None);
    let p = params();
    let m = manifest(&p, &arn("us-east-1"), None);
    let sh = &m["manifest"]["apis"]["smartHome"];
    assert!(sh["regions"]["NA"]["endpoint"]["uri"].is_string());
    assert!(sh["regions"]["EU"].is_null());
    let m = manifest(&p, &arn("sa-east-1"), None);
    assert!(m["manifest"]["apis"]["smartHome"]["regions"].is_null());
}

#[tokio::test]
async fn create_body_has_no_icons() {
    let (_f, _e, mut s) = ready("skill-no-icons").await;
    let h = FakeHttp::happy();
    apply(&mut s, &h, &params()).await.unwrap();
    let create = h
        .log()
        .into_iter()
        .find(|l| l.method == "POST" && l.url.ends_with("/v1/skills"))
        .unwrap();
    let loc = &body_json(&create)["manifest"]["publishingInformation"]["locales"]["de-DE"];
    assert!(loc["smallIconUri"].is_null() && loc["largeIconUri"].is_null());
    assert_eq!(loc["name"], "Home Assistant");
}

#[tokio::test]
async fn create_is_not_retried_on_5xx_or_transport_error() {
    for (name, answers) in [
        ("skill-create-5xx", vec![resp(503, json!({}))]),
        (
            "skill-create-429",
            vec![
                resp(429, json!({})),
                resp(202, json!({"skillId": "amzn1.ask.skill.new-1"})),
            ],
        ),
    ] {
        let (_f, _e, mut s) = ready(name).await;
        let h = FakeHttp::happy();
        h.route("POST", "$/v1/skills", answers);
        let r = apply(&mut s, &h, &params()).await;
        let creates = h
            .log()
            .iter()
            .filter(|l| l.method == "POST" && l.url.ends_with("/v1/skills"))
            .count();
        if name.ends_with("5xx") {
            assert_eq!(creates, 1);
            let err = format!("{:#}", r.unwrap_err());
            assert!(err.contains("developer console"), "{err}");
            assert_eq!(s.skill_id(), None);
        } else {
            // throttling means "not done": retried
            assert_eq!(creates, 2);
            r.unwrap();
        }
    }
    // transport error: the fake has no route, so it answers Err
    let (_f, _e, mut s) = ready("skill-create-transport").await;
    let h = FakeHttp::happy();
    h.0.lock()
        .unwrap()
        .routes
        .retain(|r| r.url != "$/v1/skills");
    let err = format!("{:#}", apply(&mut s, &h, &params()).await.unwrap_err());
    assert!(err.contains("developer console"), "{err}");
    assert_eq!(
        h.log()
            .iter()
            .filter(|l| l.method == "POST" && l.url.ends_with("/v1/skills"))
            .count(),
        1
    );
}

#[tokio::test]
async fn other_non_idempotent_calls_are_not_retried() {
    let (_f, _e, mut s) = ready("skill-import-once").await;
    let h = FakeHttp::happy();
    h.route("POST", "/imports", vec![resp(500, json!({}))]);
    assert!(apply(&mut s, &h, &params()).await.is_err());
    assert_eq!(h.count("POST", "/imports"), 1);
    // code exchange: a 5xx is not retried
    let (_f, e, mut s) = ready("skill-code-once").await;
    let url = login_url(&e.state, "amzn1.application-oa2-client.x", "u").unwrap();
    let state = url.rsplit("state=").next().unwrap().to_string();
    let h = FakeHttp::happy();
    h.route(
        "POST",
        "api.amazon.com/auth/o2/token",
        vec![resp(502, json!({}))],
    );
    assert!(
        login(
            &mut s,
            &h,
            &e.state,
            None,
            Secret::new("cs"),
            "u",
            &format!("https://l/?code=C&state={state}")
        )
        .await
        .is_err()
    );
    assert_eq!(h.count("POST", "auth/o2/token"), 1);
}

#[tokio::test]
async fn failed_manifest_after_create_continues_to_grant_and_import() {
    let (f, _e, mut s) = ready("skill-create-failed").await;
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "/status?resource=manifest",
        vec![
            resp(
                200,
                json!({"manifest": {"lastUpdateRequest": {"status": "FAILED", "errors": [{"message": "no permission to invoke"}]}}}),
            ),
            resp(
                200,
                json!({"manifest": {"lastUpdateRequest": {"status": "SUCCEEDED"}}}),
            ),
        ],
    );
    apply(&mut s, &h, &params()).await.unwrap();
    assert_eq!(f.lambda_permissions(), 1);
    assert_eq!(h.count("POST", "/imports"), 1);
}

#[tokio::test]
async fn failed_manifest_after_import_is_an_error() {
    let (_f, _e, mut s) = ready("skill-import-manifest-failed").await;
    s.set_skill_id(Some("amzn1.ask.skill.old-9")).unwrap();
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "/status?resource=manifest",
        vec![resp(
            200,
            json!({"manifest": {"lastUpdateRequest": {"status": "FAILED", "errors": [{"message": "bad"}]}}}),
        )],
    );
    assert!(apply(&mut s, &h, &params()).await.is_err());
    assert_eq!(h.count("GET", "/credentials"), 0);
}

#[tokio::test]
async fn adopts_a_skill_with_our_endpoint() {
    let (f, _e, mut s) = ready("skill-adopt").await;
    let arn = s.lambda_alias_arn().unwrap();
    let h = FakeHttp::happy();
    // two pages: the match is on the second
    h.route(
        "GET",
        "$/v1/skills?vendorId=M123",
        vec![resp(
            200,
            json!({"skills": [{"skillId": "amzn1.ask.skill.other", "apis": ["smartHome"]}, {"skillId": "amzn1.ask.skill.custom", "apis": ["custom"]}], "isTruncated": true, "nextToken": "T1"}),
        )],
    );
    h.route(
        "GET",
        "$nextToken=T1",
        vec![resp(
            200,
            json!({"skills": [{"skillId": "amzn1.ask.skill.mine", "apis": ["smartHome"]}], "isTruncated": false}),
        )],
    );
    h.route(
        "GET",
        "amzn1.ask.skill.other/stages/development/manifest",
        vec![resp(
            200,
            json!({"manifest": {"apis": {"smartHome": {"endpoint": {"uri": "arn:other"}}}}}),
        )],
    );
    h.route(
        "GET",
        "amzn1.ask.skill.mine/stages/development/manifest",
        vec![resp(
            200,
            json!({"manifest": {"apis": {"smartHome": {"endpoint": {"uri": arn}}}}}),
        )],
    );
    apply(&mut s, &h, &params()).await.unwrap();
    assert!(
        !h.log()
            .iter()
            .any(|l| l.method == "POST" && l.url.ends_with("/v1/skills"))
    );
    assert_eq!(s.skill_id().as_deref(), Some("amzn1.ask.skill.mine"));
    assert_eq!(h.count("GET", "amzn1.ask.skill.custom"), 0);
    assert_eq!(f.lambda_permissions(), 1);
}

#[tokio::test]
async fn explicit_skill_id_is_adopted() {
    let (_f, _e, mut s) = ready("skill-adopt-explicit").await;
    let h = FakeHttp::happy();
    let mut p = params();
    p.skill_id = Some("amzn1.ask.skill.given".into());
    apply(&mut s, &h, &p).await.unwrap();
    assert_eq!(s.skill_id().as_deref(), Some("amzn1.ask.skill.given"));
    assert_eq!(h.count("GET", "/v1/vendors"), 0);
    // a different id than the state's is refused
    p.skill_id = Some("amzn1.ask.skill.else".into());
    assert!(apply(&mut s, &h, &p).await.is_err());
}

#[tokio::test]
async fn retry_after_is_honoured_and_capped() {
    #[derive(Clone, Default)]
    struct Sleeps(Arc<Mutex<(u32, Vec<u64>)>>);
    impl Http for Sleeps {
        async fn send(&self, _r: Req) -> Result<Resp, String> {
            let mut g = self.0.lock().unwrap();
            g.0 += 1;
            Ok(match g.0 {
                1 => Resp {
                    status: 429,
                    headers: vec![("retry-after".into(), "7".into())],
                    body: vec![],
                },
                2 => Resp {
                    status: 429,
                    headers: vec![("retry-after".into(), "999".into())],
                    body: vec![],
                },
                _ => resp(200, json!({})),
            })
        }
        async fn sleep(&self, d: std::time::Duration) {
            self.0.lock().unwrap().1.push(d.as_secs());
        }
    }
    let h = Sleeps::default();
    let api = smapi::Smapi::new(&h, Secret::new("t"));
    assert_eq!(api.call("GET", "/x", None).await.unwrap().status, 200);
    assert_eq!(h.0.lock().unwrap().1, vec![7, 30]);
}

#[tokio::test]
async fn beta_list_failure_warns_and_already_invited_400_is_success() {
    let (_f, _e, mut s) = ready("skill-beta-400").await;
    let h = FakeHttp::happy();
    h.route("POST", "$/betaTest", vec![resp(201, json!({}))]);
    h.route("GET", "/betaTest/testers", vec![resp(500, json!({}))]);
    h.route(
        "POST",
        "/testers/add",
        vec![resp(400, json!({"message": "Tester already invited"}))],
    );
    h.route("POST", "/betaTest/start", vec![resp(200, json!({}))]);
    let mut p = params();
    p.beta_testers = vec!["a@example.org".into()];
    apply(&mut s, &h, &p).await.unwrap();
    assert_eq!(h.count("POST", "/betaTest/start"), 1);
    // another 400 is an error
    h.route(
        "POST",
        "/testers/add",
        vec![resp(400, json!({"message": "invalid email"}))],
    );
    assert!(apply(&mut s, &h, &p).await.is_err());
}

#[tokio::test]
async fn explicit_skill_id_is_verified_first() {
    let (_f, _e, mut s) = ready("skill-adopt-verify").await;
    let h = FakeHttp::happy();
    h.route(
        "GET",
        "amzn1.ask.skill.gone/stages/development/manifest",
        vec![resp(404, json!({}))],
    );
    let mut p = params();
    p.skill_id = Some("amzn1.ask.skill.gone".into());
    let err = format!("{:#}", apply(&mut s, &h, &p).await.unwrap_err());
    assert!(err.contains("404"), "{err}");
    assert_eq!(s.skill_id(), None);
    // a different endpoint only warns
    h.route(
        "GET",
        "amzn1.ask.skill.gone/stages/development/manifest",
        vec![resp(
            200,
            json!({"manifest": {"apis": {"smartHome": {"endpoint": {"uri": "arn:other"}}}}}),
        )],
    );
    apply(&mut s, &h, &p).await.unwrap();
    assert_eq!(s.skill_id().as_deref(), Some("amzn1.ask.skill.gone"));
}

#[test]
fn env_fallbacks_of_the_cli() {
    use super::cli::{resolve_redirect_url, resolve_testers};
    assert_eq!(
        resolve_redirect_url(Some("a".into()), Some("b".into())).unwrap(),
        "a"
    );
    assert_eq!(resolve_redirect_url(None, Some("b".into())).unwrap(), "b");
    assert_eq!(
        resolve_redirect_url(Some(String::new()), Some("b".into())).unwrap(),
        "b"
    );
    assert!(resolve_redirect_url(None, None).is_err());
    assert!(resolve_redirect_url(None, Some(String::new())).is_err());
    assert_eq!(
        resolve_testers(vec!["x@y.de".into()], Some("z@y.de".into())),
        ["x@y.de"]
    );
    assert_eq!(
        resolve_testers(vec![], Some("a@b.de, c@d.de,,".into())),
        ["a@b.de", "c@d.de"]
    );
    assert!(resolve_testers(vec![], None).is_empty());
}

#[tokio::test]
async fn import_token_checks_then_stores() {
    let (f, _e, mut s) = ready("skill-import").await;
    let h = FakeHttp::happy();
    import_token(
        &mut s,
        &h,
        Secret::new("newsecret"),
        Secret::new("Atzr|imported"),
    )
    .await
    .unwrap();
    let body = String::from_utf8(h.find("POST", "auth/o2/token").body).unwrap();
    assert!(body.contains("grant_type=refresh_token"));
    assert!(body.contains("client_id=amzn1.application-oa2-client.x"));
    assert_eq!(
        f.param("/ahb/test-home/smapi_refresh_token").as_deref(),
        Some("Atzr|imported")
    );
    assert_eq!(
        f.param("/ahb/test-home/lwa_client_secret").as_deref(),
        Some("newsecret")
    );
}

#[tokio::test]
async fn import_token_rejected_stores_nothing() {
    let (f, _e, mut s) = ready("skill-import-bad").await;
    let h = FakeHttp::default();
    h.route(
        "POST",
        "api.amazon.com/auth/o2/token",
        vec![resp(400, json!({"error": "invalid_grant"}))],
    );
    let err = import_token(
        &mut s,
        &h,
        Secret::new("newsecret"),
        Secret::new("Atzr|bad"),
    )
    .await
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("does not work"));
    assert!(!msg.contains("Atzr|bad") && !msg.contains("newsecret"));
    assert_eq!(
        f.param("/ahb/test-home/smapi_refresh_token").as_deref(),
        Some("Atzr|refresh")
    );
    assert_eq!(
        f.param("/ahb/test-home/lwa_client_secret").as_deref(),
        Some(SECRET)
    );
}

#[tokio::test]
async fn failed_create_removes_the_temporary_permission() {
    let (f, _e, mut s) = ready("skill-create-fails").await;
    let h = FakeHttp::happy();
    h.route(
        "POST",
        "$/v1/skills",
        vec![resp(500, json!({"message": "boom"}))],
    );
    assert!(apply(&mut s, &h, &params()).await.is_err());
    assert_eq!(f.permission_adds("AlexaSmartHomeBootstrap"), 1);
    assert!(!f.has_permission("AlexaSmartHomeBootstrap"));
    assert!(s.skill_id().is_none());
}
