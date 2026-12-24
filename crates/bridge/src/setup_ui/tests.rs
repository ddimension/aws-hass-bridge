use super::config_gen::{ConfigInput, config_toml};
use super::http::{
    HttpError, MAX_BODY, Request, allowed_peer, parse_form, parse_head, read_request,
};
use super::jobs::{JobState, scrub};
use super::pages::{self, esc};
use super::store::{IDLE, Mode, Progress, Secrets, mode};
const TEST_CSRF: &str = "test-csrf-token";
use super::*;
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::PermissionsExt;

const AWS_SECRET: &str = "wJalrXUtnFEMI-K7MDENG-bPxRfiCYEXAMPLEKEY";
const AWS_ID: &str = "AKIAIOSFODNN7EXAMPLE";
const LWA_SECRET: &str = "lwa-client-secret-0123456789";

fn dir(name: &str) -> PathBuf {
    crate::aws::tests::test_dir(name)
}

/// Stand-in for the bridge binary: echoes its arguments and the secret env var, fails on `fail`.
fn fake_exe(d: &Path) -> PathBuf {
    let p = d.join("fake-bridge.sh");
    std::fs::write(
        &p,
        "#!/bin/sh\necho \"ARGS $*\"\necho \"SECRET=$AWS_SECRET_ACCESS_KEY LWA=$AHB_LWA_CLIENT_SECRET\"\n\
         echo \"LEAK=$SUPERVISOR_TOKEN\"\necho \"URL=$AHB_LWA_REDIRECT_URL BETA=$AHB_BETA_TESTERS\"\ncase \"$1\" in fail) exit 3;; esac\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn app(name: &str) -> (App, PathBuf) {
    let d = dir(name);
    let conf = d.join("conf");
    std::fs::create_dir_all(&conf).unwrap();
    std::fs::write(d.join("lambda.zip"), "zip").unwrap();
    let exe = fake_exe(&d);
    let mut a = App::new(
        conf.clone(),
        Some(d.join("lambda.zip")),
        d.join("options.json"),
        exe,
    );
    a.csrf = TEST_CSRF.into();
    (a, conf)
}

fn get(path: &str) -> Request {
    Request {
        method: "GET".into(),
        path: path.into(),
        ..Request::default()
    }
}

fn post(path: &str, fields: &[(&str, &str)]) -> Request {
    let enc = |s: &str| crate::smapi::percent_encode(s);
    let body = std::iter::once(&("csrf", TEST_CSRF))
        .chain(fields.iter())
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&");
    Request {
        method: "POST".into(),
        path: path.into(),
        body: body.into_bytes(),
        ..Request::default()
    }
}

fn text(r: &Response) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

async fn finish_job(a: &App) -> Vec<String> {
    for _ in 0..250 {
        let j = a.job.lock().unwrap().clone();
        if let Some(j) = j {
            let g = j.lock().unwrap();
            if g.state != JobState::Running {
                return g.lines.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job did not finish");
}

fn job_state(a: &App) -> JobState {
    a.job
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .state
}

fn write_state(conf: &Path, skill: bool) {
    let mut v = json!({"version":1,"region":"eu-west-1","account_id":"1","name":"home",
        "iot_endpoint":"x-ats.iot.eu-west-1.amazonaws.com","lambda_alias_arn":"arn:aws:lambda:eu-west-1:1:function:ahb-home:live","resources":[]});
    if skill {
        v["skill_id"] = json!("amzn1.ask.skill.1");
    }
    std::fs::write(conf.join("setup.json"), v.to_string()).unwrap();
}

// ---------------------------------------------------------------------------------- http

#[test]
fn head_parsing() {
    let r = parse_head(b"POST /aws?x=1 HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\nX-Ingress-Path: /api/hassio_ingress/abc").unwrap();
    assert_eq!(
        (r.method.as_str(), r.path.as_str(), r.query.as_str()),
        ("POST", "/aws", "x=1")
    );
    assert_eq!(r.header("content-length"), Some("3"));
    assert_eq!(r.header("x-ingress-path"), Some("/api/hassio_ingress/abc"));
    assert!(parse_head(b"GET\r\n").is_err());
    assert!(parse_head(b"GET /x\r\n").is_err());
    assert!(parse_head(b"GET x HTTP/1.1\r\n").is_err());
    assert!(parse_head(b"GET /x HTTP/1.1\r\nbroken header\r\n").is_err());
}

#[test]
fn form_decoding() {
    let f = parse_form("a=1&b=x+y%21&c=%C3%A4&empty=&flag&a=2");
    assert_eq!(f["a"], "2");
    assert_eq!(f["b"], "x y!");
    assert_eq!(f["c"], "ä");
    assert_eq!(f["empty"], "");
    assert_eq!(f["flag"], "");
    assert_eq!(parse_form("k%3D=v%26w")["k="], "v&w");
}

#[tokio::test]
async fn reading_requests() {
    let raw = b"POST /amazon HTTP/1.1\r\nContent-Length: 11\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\na=1&b=hello extra-ignored";
    let r = read_request(&mut &raw[..]).await.unwrap();
    assert_eq!(r.body, b"a=1&b=hello");
    assert_eq!(r.form()["b"], "hello");
    // body limit
    let big = format!(
        "POST /x HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY + 1
    );
    assert_eq!(
        read_request(&mut big.as_bytes()).await.unwrap_err(),
        HttpError::TooLarge
    );
    let ok = format!(
        "POST /x HTTP/1.1\r\nContent-Length: {MAX_BODY}\r\n\r\n{}",
        "a".repeat(MAX_BODY)
    );
    assert_eq!(
        read_request(&mut ok.as_bytes()).await.unwrap().body.len(),
        MAX_BODY
    );
    // truncated body, chunked, garbage, empty
    let short = b"POST /x HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc";
    assert!(read_request(&mut &short[..]).await.is_err());
    assert_eq!(
        read_request(&mut &b""[..]).await.unwrap_err(),
        HttpError::Closed
    );
    let huge = vec![b'a'; 40_000];
    assert!(read_request(&mut &huge[..]).await.is_err());
}

#[test]
fn peer_filter() {
    let v4 = |a, b, c, d| IpAddr::V4(Ipv4Addr::new(a, b, c, d));
    assert!(allowed_peer(v4(172, 30, 32, 2)));
    assert!(allowed_peer(v4(127, 0, 0, 1)));
    assert!(!allowed_peer(v4(172, 30, 32, 3)));
    assert!(!allowed_peer(v4(192, 168, 1, 5)));
    assert!(allowed_peer("::ffff:172.30.32.2".parse().unwrap()));
    assert!(!allowed_peer("::1".parse().unwrap()));
}

#[tokio::test]
async fn connection_filter_and_limits() {
    let (a, _c) = app("ui-conn");
    async fn talk(a: &App, peer: IpAddr, raw: Vec<u8>) -> String {
        let (mut client, server) = tokio::io::duplex(1 << 20);
        let a2: &App = a;
        let h = handle_conn(a2, peer, server);
        let c = async {
            let _ = client.write_all(&raw).await; // the server may answer 403 without reading
            let mut out = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut client, &mut out)
                .await
                .unwrap();
            String::from_utf8_lossy(&out).into_owned()
        };
        tokio::join!(h, c).1
    }
    let ingress: IpAddr = "172.30.32.2".parse().unwrap();
    let r = talk(&a, ingress, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec()).await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    assert!(r.contains("Connection: close"));
    let r = talk(
        &a,
        "10.0.0.9".parse().unwrap(),
        b"GET / HTTP/1.1\r\n\r\n".to_vec(),
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 403"));
    let big = format!(
        "POST /amazon HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY + 1
    );
    assert!(
        talk(&a, ingress, big.into_bytes())
            .await
            .starts_with("HTTP/1.1 413")
    );
    assert!(
        talk(&a, ingress, b"BROKEN\r\n\r\n".to_vec())
            .await
            .starts_with("HTTP/1.1 400")
    );
    let r = talk(&a, ingress, b"DELETE / HTTP/1.1\r\n\r\n".to_vec()).await;
    assert!(r.starts_with("HTTP/1.1 405"));
}

#[test]
fn ingress_base_path() {
    let mut r = get("/");
    assert_eq!(r.base(), "");
    r.headers = vec![(
        "x-ingress-path".into(),
        "/api/hassio_ingress/Ab-1_x/".into(),
    )];
    assert_eq!(r.base(), "/api/hassio_ingress/Ab-1_x");
    for bad in [
        "//evil.example",
        "http://evil",
        "/a\"onload=1",
        "/a/../b",
        "/a b",
        "relative",
        "/<script>",
    ] {
        r.headers = vec![("x-ingress-path".into(), bad.into())];
        assert_eq!(r.base(), "", "{bad}");
    }
}

#[tokio::test]
async fn links_use_the_ingress_path() {
    let (a, _c) = app("ui-links");
    let mut r = get("/");
    r.headers = vec![("x-ingress-path".into(), "/api/hassio_ingress/tok".into())];
    let t = text(&route(&a, &r).await);
    assert!(t.contains("href=\"/api/hassio_ingress/tok/amazon\""));
    assert!(t.contains("href=\"/api/hassio_ingress/tok/status\""));
    let t = text(
        &route(&a, &{
            let mut r = get("/aws");
            r.headers = vec![("x-ingress-path".into(), "/api/hassio_ingress/tok".into())];
            r
        })
        .await,
    );
    assert!(t.contains("action=\"/api/hassio_ingress/tok/aws\""));
}

#[tokio::test]
async fn posts_need_the_csrf_token() {
    let (a, _c) = app("ui-csrf");
    let raw = |tok: Option<&str>| Request {
        method: "POST".into(),
        path: "/forget".into(),
        body: tok
            .map(|t| format!("csrf={t}"))
            .unwrap_or_default()
            .into_bytes(),
        ..Request::default()
    };
    assert_eq!(route(&a, &raw(None)).await.status, 403);
    assert_eq!(route(&a, &raw(Some("wrong"))).await.status, 403);
    assert_eq!(route(&a, &raw(Some("test-csrf-toke"))).await.status, 403);
    assert_eq!(route(&a, &raw(Some("test-csrf-token"))).await.status, 303);
    // an Origin that matches the host does not replace the token
    let mut r = raw(None);
    r.headers = vec![
        ("origin".into(), "https://ha.example".into()),
        ("host".into(), "ha.example".into()),
    ];
    assert_eq!(route(&a, &r).await.status, 403);
    // GETs never need it
    assert_eq!(route(&a, &get("/")).await.status, 200);
    assert!(ct_eq("abc", "abc") && !ct_eq("abc", "abd") && !ct_eq("abc", "ab"));
}

#[tokio::test]
async fn forms_carry_the_real_token() {
    let d = dir("ui-csrf-render");
    let a = App::new(
        d.clone(),
        None,
        d.join("o.json"),
        PathBuf::from("/bin/true"),
    );
    assert_eq!(a.csrf.len(), 64);
    let b = App::new(
        d.clone(),
        None,
        d.join("o.json"),
        PathBuf::from("/bin/true"),
    );
    assert_ne!(a.csrf, b.csrf);
    for p in ["/amazon", "/aws", "/login", "/skill", "/finish", "/status"] {
        let t = text(&route(&a, &get(p)).await);
        assert!(
            t.contains(&format!("name=\"csrf\" value=\"{}\"", a.csrf)),
            "{p}"
        );
        assert!(!t.contains("<csrf>"), "{p}");
    }
    let head = String::from_utf8_lossy(&route(&a, &get("/")).await.to_bytes()).into_owned();
    assert!(head.contains("Referrer-Policy: same-origin"));
}

// ---------------------------------------------------------------------------------- html

#[test]
fn user_values_are_escaped() {
    let evil = "<script>alert(1)</script>\"'&";
    assert_eq!(
        esc(evil),
        "&lt;script&gt;alert(1)&lt;/script&gt;&quot;&#39;&amp;"
    );
    let pages = [
        pages::amazon("/b", evil, true, Some(evil)),
        pages::aws(
            "/b",
            &pages::AwsForm {
                region: evil,
                name: evil,
                auto_approve: true,
                key_held: true,
                policy_json: evil,
                error: Some(evil),
            },
        ),
        pages::login("/b", Some(evil), true, true, Some(evil)),
        pages::skill(
            "/b",
            &pages::SkillForm {
                name: evil,
                locale: evil,
                countries: evil,
                privacy_url: evil,
                key_held: false,
                error: Some(evil),
            },
        ),
        pages::finish(
            "/b",
            &pages::FinishView {
                name: evil,
                iot_endpoint: evil,
                written: false,
                error: Some(evil),
            },
        ),
        pages::remove("/b", evil, false, Some(evil)),
    ];
    for p in pages {
        assert!(!p.contains("<script>"), "{p}");
    }
    let j = jobs::Job {
        id: 1,
        title: evil.into(),
        lines: vec![evil.into()],
        state: JobState::Failed,
        next: evil.into(),
    };
    let (body, _) = pages::job("/b", &j);
    assert!(!body.contains("<script>"));
    let full = pages::layout(&pages::Page {
        base: evil,
        csrf: "t",
        title: evil,
        refresh: None,
        body: String::new(),
    });
    assert!(!full.contains("<script>"));
}

#[test]
fn password_inputs_are_never_prefilled() {
    let p = pages::amazon("/b", "id", true, None);
    assert!(p.contains("type=\"password\""));
    assert!(!p.contains("type=\"password\" value"));
    for held in [true, false] {
        assert!(!pages::aws_fields(held).contains("type=\"password\" value="));
    }
}

// ---------------------------------------------------------------------------------- flows

#[tokio::test]
async fn secrets_are_never_rendered_or_stored() {
    let (a, conf) = app("ui-secrets");
    let r = route(
        &a,
        &post(
            "/amazon",
            &[
                ("client_id", "amzn1.application-oa2-client.abc"),
                ("client_secret", LWA_SECRET),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, 303);
    let r = route(
        &a,
        &post(
            "/aws",
            &[
                ("aws_key_id", AWS_ID),
                ("aws_secret", AWS_SECRET),
                ("region", "eu-west-1"),
                ("name", "home"),
                ("auto_approve", "on"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, 303, "{}", text(&r));
    let lines = finish_job(&a).await;
    let joined = lines.join("\n");
    // the child got the secret in its environment, the output shows it masked, argv has none
    assert!(joined.contains("SECRET=***"), "{joined}");
    assert!(!joined.contains(AWS_SECRET));
    assert!(joined.contains("aws-setup apply --state="));
    assert!(joined.contains("--auto-approve-linking"));
    assert!(
        joined.contains("LEAK=\n") || joined.ends_with("LEAK="),
        "{joined}"
    ); // parent env is not inherited
    for line in lines.iter().filter(|l| l.starts_with("ARGS")) {
        assert!(!line.contains(AWS_SECRET) && !line.contains(LWA_SECRET));
    }
    // no page shows a secret
    for p in [
        "/", "/amazon", "/aws", "/login", "/skill", "/finish", "/status", "/remove", "/job",
    ] {
        let t = text(&route(&a, &get(p)).await);
        for s in [AWS_SECRET, LWA_SECRET] {
            assert!(!t.contains(s), "{p} shows a secret");
        }
    }
    assert!(text(&route(&a, &get("/aws")).await).contains("im Arbeitsspeicher"));
    // nothing secret on disk
    for e in std::fs::read_dir(&conf).unwrap() {
        let t = std::fs::read_to_string(e.unwrap().path()).unwrap_or_default();
        assert!(!t.contains(AWS_SECRET) && !t.contains(LWA_SECRET));
    }
    let p = Progress::load(&conf);
    assert_eq!(p.name.as_deref(), Some("home"));
    // forgetting clears the memory
    route(&a, &post("/forget", &[])).await;
    assert!(!a.key_held());
    assert!(a.secrets.lock().unwrap().lwa_secret.is_none());
}

#[test]
fn idle_secrets_expire() {
    let t0 = Instant::now();
    let mut s = Secrets::new(t0);
    s.aws = Some(AwsKey {
        id: "i".into(),
        secret: "s".into(),
        token: None,
    });
    assert!(!s.expire(t0 + IDLE - Duration::from_secs(1)));
    assert!(s.aws.is_some());
    s.touch(t0 + Duration::from_secs(600));
    assert!(!s.expire(t0 + IDLE));
    assert!(s.expire(t0 + Duration::from_secs(600) + IDLE));
    assert!(s.aws.is_none());
}

#[tokio::test]
async fn aws_step_checks_its_inputs() {
    let (a, _c) = app("ui-aws-validate");
    let ok = [
        ("aws_key_id", AWS_ID),
        ("aws_secret", AWS_SECRET),
        ("region", "eu-west-1"),
        ("name", "home"),
    ];
    // no LWA client id yet
    let t = text(&route(&a, &post("/aws", &ok)).await);
    assert!(t.contains("Schritt 1"));
    route(
        &a,
        &post(
            "/amazon",
            &[("client_id", "cid"), ("client_secret", LWA_SECRET)],
        ),
    )
    .await;
    for (k, v) in [("region", "mars-1"), ("name", "Bad Name"), ("name", "../x")] {
        let mut f: Vec<(&str, &str)> = ok.iter().filter(|(a, _)| *a != k).cloned().collect();
        f.push((k, v));
        let r = route(&a, &post("/aws", &f)).await;
        assert_eq!(r.status, 200, "{k}={v}");
        assert!(text(&r).contains("class=\"err\""));
    }
    assert!(a.job.lock().unwrap().is_none());
    let r = route(
        &a,
        &post(
            "/aws",
            &[
                ("aws_key_id", "short"),
                ("aws_secret", "x"),
                ("region", "eu-west-1"),
                ("name", "home"),
            ],
        ),
    )
    .await;
    assert!(text(&r).contains("ungültig"));
}

#[tokio::test]
async fn only_one_job_at_a_time() {
    let (a, _c) = app("ui-one-job");
    route(
        &a,
        &post(
            "/amazon",
            &[("client_id", "cid"), ("client_secret", LWA_SECRET)],
        ),
    )
    .await;
    let f = [
        ("aws_key_id", AWS_ID),
        ("aws_secret", AWS_SECRET),
        ("region", "eu-west-1"),
        ("name", "home"),
    ];
    assert_eq!(route(&a, &post("/aws", &f)).await.status, 303);
    let second = route(&a, &post("/aws", &f)).await;
    // either still running (message) or already finished (new job): never two at once
    if second.status == 200 {
        assert!(text(&second).contains("läuft bereits"));
    }
    finish_job(&a).await;
}

#[tokio::test]
async fn login_and_skill_flow() {
    let (a, conf) = app("ui-login-skill");
    route(
        &a,
        &post(
            "/amazon",
            &[("client_id", "cid"), ("client_secret", LWA_SECRET)],
        ),
    )
    .await;
    write_state(&conf, false);
    // login link
    assert_eq!(route(&a, &post("/login/url", &[])).await.status, 303);
    let t = text(&route(&a, &get("/login")).await);
    assert!(t.contains("https://www.amazon.com/ap/oa?client_id=cid"));
    assert!(conf.join("setup.login.json").exists());
    // wrong address
    let bad = post(
        "/login",
        &[
            ("redirect_url", "https://evil.example/?code=x"),
            ("aws_key_id", AWS_ID),
            ("aws_secret", AWS_SECRET),
        ],
    );
    assert!(text(&route(&a, &bad).await).contains("class=\"err\""));
    let good = post(
        "/login",
        &[
            ("redirect_url", "https://localhost/ahb-setup?code=C&state=S"),
            ("aws_key_id", AWS_ID),
            ("aws_secret", AWS_SECRET),
        ],
    );
    assert_eq!(route(&a, &good).await.status, 303);
    let lines = finish_job(&a).await.join("\n");
    assert!(lines.contains("skill login --state="));
    // the child got the address in its environment; the shown output masks it
    assert!(lines.contains("URL=***"), "{lines}");
    assert!(
        !lines
            .lines()
            .any(|l| l.starts_with("ARGS") && l.contains("code=C"))
    );
    assert!(lines.contains("LWA=***"), "{lines}");
    assert!(Progress::load(&conf).login_done);
    // skill apply: argument form and validation
    let f = [
        ("skill_name", "Mein Haus"),
        ("locale", "de-DE"),
        ("countries", "de, at"),
        ("privacy_url", "https://example.org/p"),
        (
            "beta_testers",
            "a@example.org\n-evil@example.org,b@example.org",
        ),
    ];
    assert_eq!(route(&a, &post("/skill", &f)).await.status, 200); // "-evil" is refused? starts with '-'
    let f2 = [
        ("skill_name", "Mein Haus"),
        ("locale", "de-DE"),
        ("countries", "de, at"),
        ("privacy_url", "https://example.org/p"),
        ("beta_testers", "a@example.org\nb@example.org"),
    ];
    assert_eq!(route(&a, &post("/skill", &f2)).await.status, 303);
    let lines = finish_job(&a).await.join("\n");
    assert!(lines.contains("--skill-name=Mein Haus --locale=de-DE --country=DE --country=AT --privacy-url=https://example.org/p"), "{lines}");
    assert!(
        lines.contains("BETA=a@example.org,b@example.org"),
        "{lines}"
    );
    assert!(
        !lines
            .lines()
            .any(|l| l.starts_with("ARGS") && l.contains("a@example.org"))
    );
    for (k, v) in [
        ("locale", "xx-XX"),
        ("countries", "Germany"),
        ("privacy_url", "javascript:alert(1)"),
        ("skill_name", ""),
    ] {
        let mut g: Vec<(&str, &str)> = f2.iter().filter(|(a, _)| *a != k).cloned().collect();
        g.push((k, v));
        assert_eq!(route(&a, &post("/skill", &g)).await.status, 200, "{k}");
    }
}

#[tokio::test]
async fn skill_needs_login_first() {
    let (a, conf) = app("ui-skill-order");
    write_state(&conf, false);
    let f = [
        ("skill_name", "x"),
        ("locale", "de-DE"),
        ("countries", "DE"),
        ("aws_key_id", AWS_ID),
        ("aws_secret", AWS_SECRET),
    ];
    let t = text(&route(&a, &post("/skill", &f)).await);
    assert!(t.contains("Zuerst die Schritte 2 und 3"));
    assert!(a.job.lock().unwrap().is_none());
}

#[tokio::test]
async fn externally_configured_mode() {
    let (a, conf) = app("ui-external");
    std::fs::write(conf.join("config.toml"), "thing = \"x\"\n").unwrap();
    assert_eq!(mode(&conf, &a.options), Mode::External);
    let t = text(&route(&a, &get("/")).await);
    assert!(t.contains("Extern eingerichtet"));
    for p in ["/amazon", "/aws", "/login", "/skill", "/finish", "/remove"] {
        let t = text(&route(&a, &get(p)).await);
        assert!(t.contains("Extern eingerichtet"), "{p}");
    }
    for p in ["/amazon", "/aws", "/login", "/skill", "/finish", "/remove"] {
        let r = route(
            &a,
            &post(
                p,
                &[
                    ("confirm", "x"),
                    ("aws_key_id", AWS_ID),
                    ("aws_secret", AWS_SECRET),
                ],
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{p}");
        assert!(a.job.lock().unwrap().is_none(), "{p} started a job");
    }
    // the check works without credentials and only runs doctor
    assert_eq!(route(&a, &post("/status", &[])).await.status, 303);
    let lines = finish_job(&a).await.join("\n");
    assert!(lines.contains("ARGS doctor --config="));
    assert!(lines.contains("--skip-mqtt"));
    assert!(!lines.contains("aws-setup"));
    // with setup.json it is a wizard setup again
    write_state(&conf, true);
    assert_eq!(mode(&conf, &a.options), Mode::Wizard);
}

#[tokio::test]
async fn remove_needs_confirmation_and_cleans_up_only_on_success() {
    let (a, conf) = app("ui-remove");
    write_state(&conf, true);
    let files = [
        "cert.pem",
        "key.pem",
        "csr.pem",
        "config.toml",
        "setup.updater.key",
        "setup.ui.json",
    ];
    for f in files {
        std::fs::write(conf.join(f), "x").unwrap();
    }
    let key = [("aws_key_id", AWS_ID), ("aws_secret", AWS_SECRET)];
    // wrong confirmation
    let mut f = vec![("confirm", "other")];
    f.extend(key);
    assert!(text(&route(&a, &post("/remove", &f)).await).contains("stimmt nicht"));
    assert!(a.job.lock().unwrap().is_none());
    let mut f = vec![("confirm", "home")];
    f.extend(key);
    assert_eq!(route(&a, &post("/remove", &f)).await.status, 303);
    assert!(!a.key_held(), "the key is forgotten once the removal runs");
    let lines = finish_job(&a).await.join("\n");
    assert!(lines.contains("skill delete --state="));
    assert!(lines.contains("--yes"));
    assert!(lines.contains("aws-setup destroy --state="));
    assert_eq!(job_state(&a), JobState::Succeeded);
    for f in files.iter().chain(&["setup.json"]) {
        assert!(!conf.join(f).exists(), "{f} still there");
    }
}

#[tokio::test]
async fn failed_removal_keeps_the_files() {
    // a binary that fails on every call
    let d = dir("ui-remove-fail");
    let conf = d.join("conf");
    std::fs::create_dir_all(&conf).unwrap();
    let exe = d.join("fail.sh");
    std::fs::write(&exe, "#!/bin/sh\necho boom\nexit 1\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut a = App::new(conf.clone(), None, d.join("o.json"), exe);
    a.csrf = TEST_CSRF.into();
    write_state(&conf, false);
    std::fs::write(conf.join("cert.pem"), "x").unwrap();
    let f = [
        ("confirm", "home"),
        ("aws_key_id", AWS_ID),
        ("aws_secret", AWS_SECRET),
    ];
    assert_eq!(route(&a, &post("/remove", &f)).await.status, 303);
    finish_job(&a).await;
    assert_eq!(job_state(&a), JobState::Failed);
    assert!(conf.join("cert.pem").exists());
    assert!(conf.join("setup.json").exists());
}

#[tokio::test]
async fn status_runs_all_checks() {
    let (a, conf) = app("ui-status");
    write_state(&conf, true);
    std::fs::write(conf.join("config.toml"), "x").unwrap_or_default();
    std::fs::remove_file(conf.join("config.toml")).unwrap();
    // no key: asks for it
    let t = text(&route(&a, &post("/status", &[])).await);
    assert!(t.contains("AWS-Zugangsdaten"));
    let f = [("aws_key_id", AWS_ID), ("aws_secret", AWS_SECRET)];
    assert_eq!(route(&a, &post("/status", &f)).await.status, 303);
    let lines = finish_job(&a).await.join("\n");
    assert!(lines.contains("aws-setup status --state="));
    assert!(lines.contains("skill status --state="));
    assert!(!lines.contains("doctor")); // no config.toml yet
}

#[tokio::test]
async fn finish_writes_a_valid_config() {
    let (a, conf) = app("ui-finish");
    // missing prerequisites
    assert!(text(&route(&a, &post("/finish", &[])).await).contains("Schritt 2"));
    write_state(&conf, true);
    std::fs::write(conf.join("cert.pem"), "c").unwrap();
    std::fs::write(conf.join("key.pem"), "k").unwrap();
    std::fs::write(
        &a.options,
        json!({"deny": ["climate.boiler"], "cameras": [{"id": "gardencam", "name": "Gardencam", "whep": "http://192.168.1.8:8889/secret/garden/whep", "whep_auth": "u:p", "ice_hosts": "192.168.2.8, 192.168.2.9", "two_way_audio": true}, {"id": "kitty", "name": "Kitty", "ha_entity": "camera.kitty"}]}).to_string(),
    )
    .unwrap();
    assert_eq!(route(&a, &post("/finish", &[])).await.status, 303);
    let text_ = std::fs::read_to_string(conf.join("config.toml")).unwrap();
    let cfg = crate::config::Config::parse(&text_).unwrap();
    assert_eq!(cfg.thing, "home");
    assert_eq!(cfg.cameras.len(), 2);
    assert!(
        cfg.cameras[1].whep.is_none()
            && cfg.cameras[1].ha_entity.as_deref() == Some("camera.kitty")
    );
    assert_eq!(cfg.cameras[0].whep_auth.as_ref().unwrap().expose(), "u:p");
    assert_eq!(cfg.ha.deny, ["climate.boiler"]);
    assert_eq!(
        std::fs::metadata(conf.join("config.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    // the page after writing does not show the camera secret
    let mut r = get("/finish");
    r.query = "done=1".into();
    let t = text(&route(&a, &r).await);
    assert!(t.contains("geschrieben") && !t.contains("secret/garden"));
}

#[test]
fn config_generation() {
    let i = ConfigInput {
        thing: "home",
        iot_endpoint: "x-ats.iot.eu-west-1.amazonaws.com",
        cert: "/config/cert.pem",
        key: "/config/key.pem",
        token_file: "/tmp/ha.token",
        options: None,
    };
    let t = config_toml(&i).unwrap();
    let c = crate::config::Config::parse(&t).unwrap();
    assert_eq!(c.thing, "home");
    assert_eq!(
        c.iot_endpoint.as_deref(),
        Some("x-ats.iot.eu-west-1.amazonaws.com")
    );
    assert_eq!(c.ha.url, "http://supervisor/core");
    assert!(c.cameras.is_empty() && c.ha.deny.is_empty());
    assert!(t.contains("api = \"websocket\""));
    // hostile option values stay inside their strings
    let o = json!({"deny": ["a\"b\nc = 1"], "cameras": []});
    let t = config_toml(&ConfigInput {
        options: Some(&o),
        ..i
    })
    .unwrap();
    assert_eq!(
        crate::config::Config::parse(&t).unwrap().ha.deny,
        ["a\"b\nc = 1"]
    );
}

#[test]
fn input_validation() {
    assert!(valid_name("home") && valid_name("a-b-1"));
    assert!(
        !valid_name("") && !valid_name("A") && !valid_name("a b") && !valid_name(&"a".repeat(49))
    );
    assert_eq!(parse_countries("de, AT,").unwrap(), ["DE", "AT"]);
    assert!(
        parse_countries("").is_none()
            && parse_countries("DEU").is_none()
            && parse_countries("D1").is_none()
    );
    assert_eq!(parse_testers("a@b.de\nc@d.de, e@f.de").unwrap().len(), 3);
    assert!(parse_testers("nomail").is_none() && parse_testers("-x@y.de").is_none());
    assert!(parse_testers("").unwrap().is_empty());
    assert!(
        valid_url("https://example.org/x") && !valid_url("ftp://x") && !valid_url("https://a b")
    );
}

#[test]
fn output_is_scrubbed() {
    let s = vec!["topsecretvalue".to_string(), "ab".to_string()];
    assert_eq!(
        scrub("x topsecretvalue y topsecretvalue", &s),
        "x *** y ***"
    );
    assert_eq!(scrub("ab stays", &s), "ab stays"); // too short to be a secret
    assert_eq!(scrub("\u{1b}[32mgreen\u{1b}[0m", &[]), "green");
}

#[tokio::test]
async fn running_job_page_refreshes() {
    let (a, _c) = app("ui-job-page");
    assert_eq!(route(&a, &get("/job")).await.status, 303); // no job yet
    let j = jobs::new_job(7, "Test", "/");
    *a.job.lock().unwrap() = Some(j.clone());
    let t = text(&route(&a, &get("/job")).await);
    assert!(t.contains("http-equiv=\"refresh\""));
    j.lock().unwrap().state = JobState::Succeeded;
    let t = text(&route(&a, &get("/job")).await);
    assert!(!t.contains("http-equiv=\"refresh\"") && t.contains("Weiter"));
}

#[tokio::test]
async fn chunked_bodies() {
    let head = "POST /aws HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
    let ok = format!("{head}5;ext=1\r\na=1&b\r\n6\r\n=hello\r\n0\r\nX-Trailer: 1\r\n\r\n");
    let r = read_request(&mut ok.as_bytes()).await.unwrap();
    assert_eq!(r.body, b"a=1&b=hello");
    assert_eq!(r.form()["b"], "hello");
    let hex = format!("{head}A\r\n0123456789\r\n0\r\n\r\n");
    assert_eq!(
        read_request(&mut hex.as_bytes()).await.unwrap().body,
        b"0123456789"
    );
    let empty = "POST / HTTP/1.1\r\nTransfer-Encoding: Chunked\r\n\r\n0\r\n\r\n";
    assert!(
        read_request(&mut empty.as_bytes())
            .await
            .unwrap()
            .body
            .is_empty()
    );
    // the limit is cumulative
    let half = MAX_BODY / 2 + 1;
    let chunk = format!("{half:x}\r\n{}\r\n", "a".repeat(half));
    let big = format!("{head}{chunk}{chunk}0\r\n\r\n");
    assert_eq!(
        read_request(&mut big.as_bytes()).await.unwrap_err(),
        HttpError::TooLarge
    );
    let just = format!(
        "{head}{:x}\r\n{}\r\n0\r\n\r\n",
        MAX_BODY,
        "a".repeat(MAX_BODY)
    );
    assert_eq!(
        read_request(&mut just.as_bytes()).await.unwrap().body.len(),
        MAX_BODY
    );
    for bad in [
        format!("{head}zz\r\nab\r\n0\r\n\r\n"),
        format!("{head}\r\n0\r\n\r\n"),
        format!("{head}fffffffff\r\n"),
        format!("{head}3\r\nabcXX0\r\n\r\n"),
        format!("{head}5\r\nab"),
        format!("{head}3\r\nabc\r\n0\r\n"),
    ] {
        assert!(read_request(&mut bad.as_bytes()).await.is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn request_framing_is_strict() {
    for raw in [
        "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 3\r\n\r\n0\r\n\r\n",
        "POST / HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
        "POST / HTTP/1.1\r\nTransfer-Encoding: gzip\r\n\r\n",
        "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        "POST / HTTP/1.1\r\nContent-Length: +3\r\n\r\nabc",
        "POST / HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc",
        "POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\n",
        "POST / HTTP/1.1\r\nContent-Length:\r\n\r\n",
    ] {
        assert!(read_request(&mut raw.as_bytes()).await.is_err(), "{raw:?}");
    }
    let ok = "POST / HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc";
    assert_eq!(read_request(&mut ok.as_bytes()).await.unwrap().body, b"abc");
    let raw = "POST /x HTTP/1.1\r\nCookie: secret=1\r\nContent-Length: 0\r\n\r\n";
    let r = read_request(&mut raw.as_bytes()).await.unwrap();
    let d = http::describe_headers(&r);
    assert!(d.contains("cookie") && !d.contains("secret=1"));
}

#[tokio::test]
async fn options_based_setups_are_external() {
    let (a, conf) = app("ui-options-external");
    assert_eq!(a.mode(), Mode::Wizard);
    std::fs::write(
        &a.options,
        json!({"thing": "home", "iot_endpoint": ""}).to_string(),
    )
    .unwrap();
    assert_eq!(a.mode(), Mode::Wizard);
    let both = json!({"thing": "home", "iot_endpoint": "x-ats.iot.eu-west-1.amazonaws.com"});
    std::fs::write(&a.options, both.to_string()).unwrap();
    assert_eq!(a.mode(), Mode::External);
    assert!(text(&route(&a, &get("/aws")).await).contains("Extern eingerichtet"));
    // a wizard setup (setup.json) wins
    write_state(&conf, false);
    assert_eq!(a.mode(), Mode::Wizard);
}
