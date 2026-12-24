//! `aws-hass-bridge setup-ui`: the add-on's setup wizard (HA ingress panel). A small hand-written
//! HTTP server; the work is done by child processes of this binary (see `jobs`). Secrets live in
//! memory only (`store::Secrets`) and are never rendered, logged or written.

mod config_gen;
mod http;
mod jobs;
mod pages;
mod store;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use clap::Args as ClapArgs;
use http::{HttpError, Request, Response, allowed_peer, read_request};
use jobs::{Post, Stage};
use pages::{
    AwsForm, FinishView, LOCALES, Page, REDIRECT_URI, REGIONS, SkillForm, Step, error_box, esc,
    layout,
};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use store::{AwsKey, Mode, Progress, Secrets, StateInfo, config_path, mode as mode_of, state_path};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

#[derive(ClapArgs)]
pub struct Args {
    /// Add-on config folder (setup.json, key.pem, cert.pem, config.toml)
    #[arg(long, default_value = "/config")]
    conf_dir: PathBuf,
    #[arg(long, default_value = "0.0.0.0:8099")]
    listen: String,
    /// Lambda zip shipped with the add-on
    #[arg(long)]
    lambda_zip: Option<PathBuf>,
    /// Add-on options (deny and cameras are copied into the generated config)
    #[arg(long, default_value = "/data/options.json")]
    options: PathBuf,
}

pub struct App {
    conf: PathBuf,
    lambda_zip: Option<PathBuf>,
    options: PathBuf,
    exe: PathBuf,
    /// Random per-process token every POST must carry (hidden form field `csrf`)
    csrf: String,
    secrets: Mutex<Secrets>,
    job: Mutex<Option<jobs::SharedJob>>,
    next_id: AtomicU64,
}

impl App {
    pub fn new(conf: PathBuf, lambda_zip: Option<PathBuf>, options: PathBuf, exe: PathBuf) -> Self {
        App {
            conf,
            lambda_zip,
            options,
            exe,
            csrf: random_token(),
            secrets: Mutex::new(Secrets::new(Instant::now())),
            job: Mutex::new(None),
            next_id: AtomicU64::new(1),
        }
    }

    fn mode(&self) -> Mode {
        mode_of(&self.conf, &self.options)
    }

    fn key_held(&self) -> bool {
        self.secrets.lock().unwrap().aws.is_some()
    }

    fn page(&self, req: &Request, title: &str, body: String) -> Response {
        Response::html(
            200,
            layout(&Page {
                base: &req.base(),
                csrf: &self.csrf,
                title,
                refresh: None,
                body,
            }),
        )
    }
}

/// 32 random bytes, hex.
fn random_token() -> String {
    crate::fsutil::random_hex(32).expect("the system random source works")
}

/// Compares without stopping at the first difference.
pub fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

pub async fn run(a: Args) -> Result<std::process::ExitCode> {
    let exe = std::env::current_exe().context("finding the bridge binary")?;
    let app = std::sync::Arc::new(App::new(a.conf_dir, a.lambda_zip, a.options, exe));
    let listener = tokio::net::TcpListener::bind(&a.listen)
        .await
        .with_context(|| format!("listening on {}", a.listen))?;
    tracing::info!("setup UI listening on {}", a.listen);
    let ticker = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if ticker.secrets.lock().unwrap().expire(Instant::now()) {
                tracing::info!("setup UI: credentials forgotten after 30 minutes without activity");
            }
        }
    });
    loop {
        // an accept error (e.g. too many open files) must never end the UI loop
        let (stream, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!("setup UI: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let app = app.clone();
        tokio::spawn(async move {
            handle_conn(&app, peer.ip(), stream).await;
        });
    }
}

/// One connection: filter by peer, read, route, answer.
pub async fn handle_conn<S: AsyncRead + AsyncWrite + Unpin>(app: &App, peer: IpAddr, mut s: S) {
    let resp = if !allowed_peer(peer) {
        Response::text(403, "forbidden")
    } else {
        match tokio::time::timeout(Duration::from_secs(15), read_request(&mut s)).await {
            Ok(Ok(req)) => {
                if req.method == "POST" {
                    tracing::debug!(
                        "setup UI: POST {} {}",
                        req.path,
                        http::describe_headers(&req)
                    );
                }
                route(app, &req).await
            }
            Ok(Err(HttpError::TooLarge)) => Response::text(413, "request body too large"),
            Ok(Err(HttpError::Closed)) | Err(_) => return,
            Ok(Err(HttpError::BadRequest(m))) => Response::text(400, m),
        }
    };
    let _ = s.write_all(&resp.to_bytes()).await;
    let _ = s.shutdown().await;
}

// ------------------------------------------------------------------------------ validation

pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn plain(s: &str, max: usize) -> bool {
    !s.is_empty() && s.chars().count() <= max && !s.chars().any(|c| c.is_control())
}

fn valid_client_id(s: &str) -> bool {
    s.len() <= 200
        && !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_secret(s: &str) -> bool {
    s.len() <= 400 && !s.is_empty() && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub fn parse_countries(s: &str) -> Option<Vec<String>> {
    let v: Vec<String> = s
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let ok = !v.is_empty()
        && v.len() <= 20
        && v.iter()
            .all(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()));
    ok.then_some(v)
}

pub fn parse_testers(s: &str) -> Option<Vec<String>> {
    let v: Vec<String> = s
        .split(['\n', '\r', ',', ';', ' '])
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(String::from)
        .collect();
    let ok = v.len() <= 20
        && v.iter().all(|e| {
            e.len() <= 254
                && e.contains('@')
                && !e.starts_with('-')
                && !e.chars().any(|c| c.is_control() || c.is_whitespace())
        });
    ok.then_some(v)
}

fn valid_url(s: &str) -> bool {
    s.len() <= 500
        && (s.starts_with("https://") || s.starts_with("http://"))
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

// ------------------------------------------------------------------------------ helpers

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn field<'a>(f: &'a HashMap<String, String>, k: &str) -> &'a str {
    f.get(k).map_or("", |v| v.trim())
}

impl App {
    /// Reads the AWS key fields of a form. Empty fields keep the key in memory. `Err` = invalid input.
    fn take_aws(&self, f: &HashMap<String, String>) -> Result<Option<AwsKey>, String> {
        let id = field(f, "aws_key_id");
        let secret = field(f, "aws_secret");
        let token = field(f, "aws_token");
        let mut s = self.secrets.lock().unwrap();
        if id.is_empty() && secret.is_empty() {
            return Ok(s.aws.clone());
        }
        if !(16..=128).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err("Die AWS Access Key ID sieht ungültig aus.".into());
        }
        if !valid_secret(secret) {
            return Err("Der AWS Secret Access Key fehlt oder ist ungültig.".into());
        }
        if token.len() > 4096 || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err("Der Session Token ist ungültig.".into());
        }
        let key = AwsKey {
            id: id.into(),
            secret: secret.into(),
            token: (!token.is_empty()).then(|| token.into()),
        };
        s.aws = Some(key.clone());
        Ok(Some(key))
    }

    fn start(
        &self,
        req: &Request,
        title: &str,
        next: &str,
        stages: Vec<Stage>,
        scrub: Vec<String>,
    ) -> Response {
        let mut slot = self.job.lock().unwrap();
        if let Some(j) = slot.as_ref()
            && j.lock().unwrap().state == jobs::JobState::Running
        {
            return self.page(
                req,
                title,
                error_box("Es läuft bereits ein Vorgang. Bitte warte, bis er fertig ist.")
                    + &format!(
                        "<p><a href=\"{}/job\">Zum laufenden Vorgang</a></p>",
                        esc(&req.base())
                    ),
            );
        }
        let job = jobs::new_job(self.next_id.fetch_add(1, Ordering::SeqCst), title, next);
        *slot = Some(job.clone());
        tokio::spawn(jobs::run_stages(
            job,
            self.exe.clone(),
            self.conf.clone(),
            stages,
            scrub,
        ));
        Response::redirect(&format!("{}/job", req.base()))
    }
}

fn aws_env(k: &AwsKey) -> Vec<(String, String)> {
    let mut v = vec![
        ("AWS_ACCESS_KEY_ID".to_string(), k.id.clone()),
        ("AWS_SECRET_ACCESS_KEY".to_string(), k.secret.clone()),
    ];
    if let Some(t) = &k.token {
        v.push(("AWS_SESSION_TOKEN".into(), t.clone()));
    }
    v
}

fn scrub_list_with(k: Option<&AwsKey>, lwa: Option<&str>, extra: &[&str]) -> Vec<String> {
    let mut v = scrub_list(k, lwa);
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

fn scrub_list(k: Option<&AwsKey>, lwa: Option<&str>) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(k) = k {
        v.push(k.secret.clone());
        v.extend(k.token.clone());
    }
    v.extend(lwa.map(String::from));
    v
}

/// Environment the doctor child needs to reach Home Assistant.
fn ha_env() -> Vec<(String, String)> {
    [
        "AHB_HA_URL",
        "AHB_HA_WS_URL",
        "AHB_HA_TOKEN_FILE",
        "RUST_LOG",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
    .collect()
}

fn with_env(mut s: Stage, env: &[(String, String)]) -> Stage {
    s.env = env.to_vec();
    s
}

// ------------------------------------------------------------------------------ routing

const WIZARD_PATHS: [&str; 7] = [
    "/amazon",
    "/aws",
    "/login",
    "/login/url",
    "/skill",
    "/finish",
    "/remove",
];

pub async fn route(app: &App, req: &Request) -> Response {
    let post = match req.method.as_str() {
        "GET" => false,
        "POST" => true,
        _ => return Response::text(405, "method not allowed"),
    };
    {
        // only a POST counts as activity: a page that refreshes itself must not keep secrets alive
        let mut s = app.secrets.lock().unwrap();
        let now = Instant::now();
        s.expire(now);
        if post {
            s.touch(now);
        }
    }
    if post && !ct_eq(req.form().get("csrf").map_or("", |t| t.as_str()), &app.csrf) {
        return Response::text(403, "missing or wrong CSRF token");
    }
    let path = req.path.as_str();
    if app.mode() == Mode::External && WIZARD_PATHS.contains(&path) {
        return app.page(
            req,
            "Nicht verfügbar",
            pages::dashboard(&req.base(), Mode::External, &[], false),
        );
    }
    match (post, path) {
        (false, "/") => app.dashboard(req),
        (false, "/amazon") => app.amazon_get(req, None),
        (true, "/amazon") => app.amazon_post(req),
        (false, "/aws") => app.aws_get(req, None),
        (true, "/aws") => app.aws_post(req),
        (false, "/login") => app.login_get(req, None),
        (true, "/login/url") => app.login_url_post(req),
        (true, "/login") => app.login_post(req),
        (false, "/skill") => app.skill_get(req, None),
        (true, "/skill") => app.skill_post(req),
        (false, "/finish") => app.finish_get(req, None),
        (true, "/finish") => app.finish_post(req),
        (false, "/status") => app.status_get(req),
        (true, "/status") => app.status_post(req),
        (false, "/remove") => app.remove_get(req, None),
        (true, "/remove") => app.remove_post(req),
        (true, "/forget") => {
            app.secrets.lock().unwrap().clear();
            Response::redirect(&format!("{}/", req.base()))
        }
        (false, "/job") => app.job_get(req),
        _ => Response::text(404, "not found"),
    }
}

impl App {
    fn dashboard(&self, req: &Request) -> Response {
        let m = self.mode();
        let p = Progress::load(&self.conf);
        let st = StateInfo::load(&self.conf);
        let steps = [
            Step {
                label: "1. Amazon-Entwicklerkonto und Login with Amazon",
                path: "/amazon",
                done: p.lwa_client_id.is_some(),
            },
            Step {
                label: "2. AWS einrichten",
                path: "/aws",
                done: st.as_ref().is_some_and(|s| s.lambda_alias_arn.is_some()),
            },
            Step {
                label: "3. Bei Amazon anmelden",
                path: "/login",
                done: p.login_done,
            },
            Step {
                label: "4. Alexa-Skill anlegen",
                path: "/skill",
                done: st.as_ref().is_some_and(|s| s.skill_id.is_some()),
            },
            Step {
                label: "5. Fertig: Bridge konfigurieren",
                path: "/finish",
                done: config_path(&self.conf).exists(),
            },
        ];
        self.page(
            req,
            "Einrichtung",
            pages::dashboard(
                &req.base(),
                m,
                &steps,
                self.secrets.lock().unwrap().holds_any(),
            ),
        )
    }

    fn amazon_get(&self, req: &Request, error: Option<&str>) -> Response {
        let p = Progress::load(&self.conf);
        let held = self.secrets.lock().unwrap().lwa_secret.is_some();
        self.page(
            req,
            "Amazon Developer",
            pages::amazon(
                &req.base(),
                p.lwa_client_id.as_deref().unwrap_or(""),
                held,
                error,
            ),
        )
    }

    fn amazon_post(&self, req: &Request) -> Response {
        let f = req.form();
        let id = field(&f, "client_id");
        let secret = field(&f, "client_secret");
        if !valid_client_id(id) {
            return self.amazon_get(
                req,
                Some("Die Client ID fehlt oder enthält ungültige Zeichen."),
            );
        }
        {
            let mut s = self.secrets.lock().unwrap();
            if secret.is_empty() {
                if s.lwa_secret.is_none() {
                    drop(s);
                    return self.amazon_get(req, Some("Bitte das Client Secret eintragen."));
                }
            } else if !valid_secret(secret) {
                drop(s);
                return self.amazon_get(req, Some("Das Client Secret ist ungültig."));
            } else {
                s.lwa_secret = Some(secret.into());
            }
        }
        if let Err(e) = Progress::update(&self.conf, |p| p.lwa_client_id = Some(id.into())) {
            return self.amazon_get(req, Some(&format!("Speichern fehlgeschlagen: {e}")));
        }
        Response::redirect(&format!("{}/aws", req.base()))
    }

    fn aws_get(&self, req: &Request, error: Option<&str>) -> Response {
        let p = Progress::load(&self.conf);
        let name = p.name.clone().unwrap_or_else(|| "home".into());
        self.aws_page(
            req,
            p.region.as_deref().unwrap_or("eu-west-1"),
            &name,
            p.auto_approve.unwrap_or(true),
            error,
        )
    }

    fn aws_page(
        &self,
        req: &Request,
        region: &str,
        name: &str,
        auto: bool,
        error: Option<&str>,
    ) -> Response {
        let policy_name = valid_name(name).then_some(name);
        let policy =
            serde_json::to_string_pretty(&crate::aws::policy::bootstrap_policy(policy_name))
                .unwrap_or_default();
        self.page(
            req,
            "AWS einrichten",
            pages::aws(
                &req.base(),
                &AwsForm {
                    region,
                    name,
                    auto_approve: auto,
                    key_held: self.key_held(),
                    policy_json: &policy,
                    error,
                },
            ),
        )
    }

    fn aws_post(&self, req: &Request) -> Response {
        let f = req.form();
        let region = field(&f, "region");
        let name = field(&f, "name");
        let auto = f.get("auto_approve").is_some_and(|v| v == "on");
        let fail = |m: &str| self.aws_page(req, region, name, auto, Some(m));
        if !REGIONS.contains(&region) {
            return fail("Ungültige Region.");
        }
        if !valid_name(name) {
            return fail(
                "Der Name darf nur aus Kleinbuchstaben, Ziffern und Bindestrichen bestehen (höchstens 48 Zeichen).",
            );
        }
        let key = match self.take_aws(&f) {
            Err(m) => return fail(&m),
            Ok(None) => return fail("Bitte die AWS-Zugangsdaten eintragen."),
            Ok(Some(k)) => k,
        };
        let p = Progress::load(&self.conf);
        let Some(client_id) = p.lwa_client_id.clone() else {
            return fail("Zuerst Schritt 1 (Amazon-Entwicklerkonto) ausfüllen.");
        };
        let Some(zip) = self.lambda_zip.as_ref().filter(|z| z.exists()) else {
            return fail(
                "Die Lambda-Datei des Add-ons fehlt (lambda.zip). Das Add-on neu installieren.",
            );
        };
        if let Err(e) = Progress::update(&self.conf, |p| {
            p.region = Some(region.into());
            p.name = Some(name.into());
            p.auto_approve = Some(auto);
        }) {
            return fail(&format!("Speichern fehlgeschlagen: {e}"));
        }
        let conf = &self.conf;
        let state = path_str(&state_path(conf));
        let mut apply = vec![
            "aws-setup".to_string(),
            "apply".into(),
            format!("--state={state}"),
            format!("--name={name}"),
            format!("--region={region}"),
            format!("--csr={}", path_str(&conf.join("csr.pem"))),
            format!("--cert-out={}", path_str(&conf.join("cert.pem"))),
            format!("--lambda-zip={}", path_str(zip)),
            format!("--lwa-client-id={client_id}"),
        ];
        if auto {
            apply.push("--auto-approve-linking".into());
        }
        let stages = vec![
            Stage::new(
                "Schlüssel und Zertifikatsanfrage",
                vec![
                    "keygen".into(),
                    format!("--dir={}", path_str(conf)),
                    format!("--cn={name}"),
                ],
            ),
            with_env(Stage::new("AWS einrichten", apply), &aws_env(&key)),
        ];
        let scrub = scrub_list(Some(&key), None);
        self.start(req, "AWS einrichten", "/login", stages, scrub)
    }

    fn login_get(&self, req: &Request, error: Option<&str>) -> Response {
        let (url, secret_held, key_held) = {
            let s = self.secrets.lock().unwrap();
            (s.login_url.clone(), s.lwa_secret.is_some(), s.aws.is_some())
        };
        let mut body = String::new();
        if StateInfo::load(&self.conf).is_none() {
            body.push_str(&pages::note_box(
                "Zuerst Schritt 2 (AWS einrichten) abschließen.",
            ));
        }
        body.push_str(&pages::login(
            &req.base(),
            url.as_deref(),
            secret_held,
            key_held,
            error,
        ));
        self.page(req, "Bei Amazon anmelden", body)
    }

    fn login_url_post(&self, req: &Request) -> Response {
        let p = Progress::load(&self.conf);
        let Some(id) = p.lwa_client_id else {
            return self.login_get(req, Some("Zuerst Schritt 1 ausfüllen."));
        };
        match crate::skill::login_url(&state_path(&self.conf), &id, REDIRECT_URI) {
            Ok(u) => {
                self.secrets.lock().unwrap().login_url = Some(u);
                Response::redirect(&format!("{}/login", req.base()))
            }
            Err(e) => self.login_get(req, Some(&format!("Link konnte nicht erzeugt werden: {e}"))),
        }
    }

    fn login_post(&self, req: &Request) -> Response {
        let f = req.form();
        let redir = field(&f, "redirect_url");
        let fail = |m: &str| self.login_get(req, Some(m));
        if redir.len() > 4096
            || !redir.starts_with(REDIRECT_URI)
            || redir.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return fail(
                "Das ist nicht die Adresse nach der Anmeldung (sie beginnt mit https://localhost/ahb-setup).",
            );
        }
        let secret = field(&f, "client_secret");
        if !secret.is_empty() {
            if !valid_secret(secret) {
                return fail("Das Client Secret ist ungültig.");
            }
            self.secrets.lock().unwrap().lwa_secret = Some(secret.into());
        }
        let key = match self.take_aws(&f) {
            Err(m) => return fail(&m),
            Ok(None) => return fail("Bitte die AWS-Zugangsdaten eintragen."),
            Ok(Some(k)) => k,
        };
        let Some(lwa) = self.secrets.lock().unwrap().lwa_secret.clone() else {
            return fail("Bitte das Client Secret eintragen.");
        };
        let p = Progress::load(&self.conf);
        let Some(client_id) = p.lwa_client_id else {
            return fail("Zuerst Schritt 1 ausfüllen.");
        };
        if StateInfo::load(&self.conf).is_none() {
            return fail("Zuerst Schritt 2 (AWS einrichten) abschließen.");
        }
        let mut env = aws_env(&key);
        env.push(("AHB_LWA_CLIENT_SECRET".into(), lwa.clone()));
        // the one-time code stays out of argv
        env.push(("AHB_LWA_REDIRECT_URL".into(), redir.to_string()));
        let mut st = with_env(
            Stage::new(
                "Bei Amazon anmelden",
                vec![
                    "skill".into(),
                    "login".into(),
                    format!("--state={}", path_str(&state_path(&self.conf))),
                    format!("--client-id={client_id}"),
                    format!("--redirect-uri={REDIRECT_URI}"),
                ],
            ),
            &env,
        );
        st.post = Some(Post::LoginDone);
        self.secrets.lock().unwrap().login_url = None;
        self.start(
            req,
            "Bei Amazon anmelden",
            "/skill",
            vec![st],
            scrub_list_with(Some(&key), Some(&lwa), &[redir]),
        )
    }

    fn skill_get(&self, req: &Request, error: Option<&str>) -> Response {
        let p = Progress::load(&self.conf);
        self.skill_page(
            req,
            p.skill_name.as_deref().unwrap_or("Home Assistant"),
            p.locale.as_deref().unwrap_or("de-DE"),
            p.countries.as_deref().unwrap_or("DE"),
            p.privacy_url.as_deref().unwrap_or(""),
            error,
        )
    }

    fn skill_page(
        &self,
        req: &Request,
        name: &str,
        locale: &str,
        countries: &str,
        privacy: &str,
        error: Option<&str>,
    ) -> Response {
        let mut body = String::new();
        let p = Progress::load(&self.conf);
        if !p.login_done {
            body.push_str(&pages::note_box(
                "Zuerst Schritt 3 (bei Amazon anmelden) abschließen.",
            ));
        }
        body.push_str(&pages::skill(
            &req.base(),
            &SkillForm {
                name,
                locale,
                countries,
                privacy_url: privacy,
                key_held: self.key_held(),
                error,
            },
        ));
        self.page(req, "Alexa-Skill", body)
    }

    fn skill_post(&self, req: &Request) -> Response {
        let f = req.form();
        let name = field(&f, "skill_name");
        let locale = field(&f, "locale");
        let countries = field(&f, "countries");
        let privacy = field(&f, "privacy_url");
        let fail = |m: &str| self.skill_page(req, name, locale, countries, privacy, Some(m));
        if !plain(name, 50) {
            return fail("Der Skill-Name fehlt oder ist zu lang.");
        }
        if !LOCALES.contains(&locale) {
            return fail("Ungültige Sprache.");
        }
        let Some(country_list) = parse_countries(countries) else {
            return fail("Länder bitte als zweibuchstabige Kürzel angeben, z. B. DE, AT.");
        };
        if !privacy.is_empty() && !valid_url(privacy) {
            return fail("Die Datenschutz-URL muss mit https:// beginnen.");
        }
        let Some(testers) = parse_testers(f.get("beta_testers").map_or("", |s| s.as_str())) else {
            return fail("Ungültige E-Mail-Adresse bei den Beta-Testern (höchstens 20).");
        };
        let key = match self.take_aws(&f) {
            Err(m) => return fail(&m),
            Ok(None) => return fail("Bitte die AWS-Zugangsdaten eintragen."),
            Ok(Some(k)) => k,
        };
        let p = Progress::load(&self.conf);
        if !p.login_done || StateInfo::load(&self.conf).is_none() {
            return fail("Zuerst die Schritte 2 und 3 abschließen.");
        }
        let _ = Progress::update(&self.conf, |p| {
            p.skill_name = Some(name.into());
            p.locale = Some(locale.into());
            p.countries = Some(country_list.join(", "));
            p.privacy_url = (!privacy.is_empty()).then(|| privacy.into());
        });
        let mut args = vec![
            "skill".to_string(),
            "apply".into(),
            format!("--state={}", path_str(&state_path(&self.conf))),
            format!("--skill-name={name}"),
            format!("--locale={locale}"),
        ];
        args.extend(country_list.iter().map(|c| format!("--country={c}")));
        if !privacy.is_empty() {
            args.push(format!("--privacy-url={privacy}"));
        }
        let mut env = aws_env(&key);
        if !testers.is_empty() {
            // e-mail addresses stay out of argv
            env.push(("AHB_BETA_TESTERS".into(), testers.join(",")));
        }
        let st = with_env(Stage::new("Skill anlegen", args), &env);
        self.start(
            req,
            "Alexa-Skill",
            "/finish",
            vec![st],
            scrub_list(Some(&key), None),
        )
    }

    fn finish_get(&self, req: &Request, error: Option<&str>) -> Response {
        let st = StateInfo::load(&self.conf);
        let name = st.as_ref().map_or("", |s| s.name.as_str());
        let ep = st
            .as_ref()
            .and_then(|s| s.iot_endpoint.as_deref())
            .unwrap_or("");
        let mut body = String::new();
        if st.is_none() {
            body.push_str(&pages::note_box(
                "Zuerst Schritt 2 (AWS einrichten) abschließen.",
            ));
        }
        body.push_str(&pages::finish(
            &req.base(),
            &FinishView {
                name,
                iot_endpoint: ep,
                written: config_path(&self.conf).exists()
                    && error.is_none()
                    && req.query == "done=1",
                error,
            },
        ));
        self.page(req, "Fertig", body)
    }

    fn finish_post(&self, req: &Request) -> Response {
        let Some(st) = StateInfo::load(&self.conf) else {
            return self.finish_get(req, Some("Zuerst Schritt 2 (AWS einrichten) abschließen."));
        };
        let Some(ep) = st.iot_endpoint.clone() else {
            return self.finish_get(
                req,
                Some("Im Setup fehlt der IoT-Endpunkt; Schritt 2 wiederholen."),
            );
        };
        let cert = self.conf.join("cert.pem");
        let key = self.conf.join("key.pem");
        if !cert.exists() || !key.exists() {
            return self.finish_get(
                req,
                Some("cert.pem oder key.pem fehlt; Schritt 2 wiederholen."),
            );
        }
        let options: Option<serde_json::Value> = std::fs::read_to_string(&self.options)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        let text = match config_gen::config_toml(&config_gen::ConfigInput {
            thing: &st.name,
            iot_endpoint: &ep,
            cert: &path_str(&cert),
            key: &path_str(&key),
            token_file: "/tmp/ha.token",
            options: options.as_ref(),
        }) {
            Ok(t) => t,
            Err(e) => return self.finish_get(req, Some(&format!("Konfiguration fehlerhaft: {e}"))),
        };
        if let Err(e) = crate::config::Config::parse(&text) {
            return self.finish_get(
                req,
                Some(&format!("Die erzeugte Konfiguration ist ungültig: {e:#}")),
            );
        }
        if let Err(e) =
            crate::fsutil::write_atomic(&config_path(&self.conf), text.as_bytes(), 0o600)
        {
            return self.finish_get(req, Some(&format!("Schreiben fehlgeschlagen: {e:#}")));
        }
        Response::redirect(&format!("{}/finish?done=1", req.base()))
    }

    fn status_get(&self, req: &Request) -> Response {
        let m = self.mode();
        let no_cfg = !config_path(&self.conf).exists();
        self.page(
            req,
            "Status",
            pages::status(&req.base(), m, self.key_held(), m == Mode::Wizard && no_cfg),
        )
    }

    fn status_post(&self, req: &Request) -> Response {
        let m = self.mode();
        let doctor = Stage {
            stop_on_fail: false,
            env: ha_env(),
            ..Stage::new(
                "Bridge-Konfiguration prüfen (doctor)",
                vec![
                    "doctor".into(),
                    format!("--config={}", path_str(&config_path(&self.conf))),
                    // a second IoT connection with the thing's client id would kick the live bridge off
                    "--skip-mqtt".into(),
                ],
            )
        };
        let has_cfg = config_path(&self.conf).exists();
        if m == Mode::External {
            return self.start(req, "Status", "/status", vec![doctor], vec![]);
        }
        let f = req.form();
        let key = match self.take_aws(&f) {
            Err(e) => {
                return self.page(
                    req,
                    "Status",
                    error_box(&e) + &pages::status(&req.base(), m, false, !has_cfg),
                );
            }
            Ok(None) => {
                return self.page(
                    req,
                    "Status",
                    error_box("Bitte die AWS-Zugangsdaten eintragen.")
                        + &pages::status(&req.base(), m, false, !has_cfg),
                );
            }
            Ok(Some(k)) => k,
        };
        let state = format!("--state={}", path_str(&state_path(&self.conf)));
        let env = aws_env(&key);
        let mut stages = vec![
            Stage {
                stop_on_fail: false,
                ..with_env(
                    Stage::new(
                        "AWS-Ressourcen",
                        vec!["aws-setup".into(), "status".into(), state.clone()],
                    ),
                    &env,
                )
            },
            Stage {
                stop_on_fail: false,
                ..with_env(
                    Stage::new("Alexa-Skill", vec!["skill".into(), "status".into(), state]),
                    &env,
                )
            },
        ];
        if has_cfg {
            stages.push(doctor);
        }
        self.start(
            req,
            "Status",
            "/status",
            stages,
            scrub_list(Some(&key), None),
        )
    }

    fn remove_get(&self, req: &Request, error: Option<&str>) -> Response {
        let st = StateInfo::load(&self.conf);
        let Some(st) = st else {
            return self.page(
                req,
                "Alles entfernen",
                pages::note_box("Es gibt nichts zu entfernen: keine <code>setup.json</code> im Konfigurationsordner."),
            );
        };
        self.page(
            req,
            "Alles entfernen",
            pages::remove(&req.base(), &st.name, self.key_held(), error),
        )
    }

    fn remove_post(&self, req: &Request) -> Response {
        let Some(st) = StateInfo::load(&self.conf) else {
            return self.remove_get(req, None);
        };
        let f = req.form();
        if field(&f, "confirm") != st.name {
            return self.remove_get(req, Some("Der eingetippte Name stimmt nicht."));
        }
        let key = match self.take_aws(&f) {
            Err(m) => return self.remove_get(req, Some(&m)),
            Ok(None) => return self.remove_get(req, Some("Bitte die AWS-Zugangsdaten eintragen.")),
            Ok(Some(k)) => k,
        };
        let state = format!("--state={}", path_str(&state_path(&self.conf)));
        let env = aws_env(&key);
        let mut stages = Vec::new();
        if st.skill_id.is_some() {
            stages.push(with_env(
                Stage::new(
                    "Skill löschen",
                    vec![
                        "skill".into(),
                        "delete".into(),
                        state.clone(),
                        "--yes".into(),
                    ],
                ),
                &env,
            ));
        }
        let mut destroy = with_env(
            Stage::new(
                "AWS-Ressourcen löschen",
                vec!["aws-setup".into(), "destroy".into(), state],
            ),
            &env,
        );
        let c = &self.conf;
        destroy.post = Some(Post::RemoveFiles(
            [
                "cert.pem",
                "key.pem",
                "csr.pem",
                "config.toml",
                "setup.updater.key",
                "setup.login.json",
                "setup.ui.json",
                "setup.json",
            ]
            .iter()
            .map(|n| c.join(n))
            .collect(),
        ));
        stages.push(destroy);
        let r = self.start(
            req,
            "Alles entfernen",
            "/",
            stages,
            scrub_list(Some(&key), None),
        );
        // the step is done once it runs: do not keep the key around
        if r.status == 303 {
            self.secrets.lock().unwrap().clear();
        }
        r
    }

    fn job_get(&self, req: &Request) -> Response {
        let Some(job) = self.job.lock().unwrap().clone() else {
            return Response::redirect(&format!("{}/", req.base()));
        };
        let j = job.lock().unwrap();
        let (body, refresh) = pages::job(&req.base(), &j);
        Response::html(
            200,
            layout(&Page {
                base: &req.base(),
                csrf: &self.csrf,
                title: &j.title,
                refresh,
                body,
            }),
        )
    }
}
