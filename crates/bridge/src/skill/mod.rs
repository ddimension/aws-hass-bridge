//! Alexa skill setup through the Skill Management API (SMAPI), the Rust port of
//! `infra/scripts/smapi*.sh` and `infra/modules/skill` (see docs/skill-setup.md).
//!
//! * `lwa`: Login with Amazon (login URL, code exchange, refresh)
//! * `smapi`: HTTP trait and the SMAPI client
//! * `package`: the skill package zip with icons
//! * `cli`: the `skill` subcommands
//!
//! The AWS side (SSM parameters, Lambda permission, state file) goes through
//! [`crate::aws::provision::Setup`]. No value of a secret is printed or put in an error.

pub mod cli;
pub mod lwa;
pub mod package;
pub mod smapi;
#[cfg(test)]
mod tests;

use crate::aws::Secret;
use crate::aws::client::Transport;
use crate::aws::provision::{SecretParams, Setup};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use smapi::{Http, Resp, Smapi, truncate};
use std::path::Path;
use std::time::Duration;

const MANIFEST_TRIES: usize = 24;
const MANIFEST_POLL: Duration = Duration::from_secs(5);
const IMPORT_TRIES: usize = 30;
const IMPORT_POLL: Duration = Duration::from_secs(4);

fn say(msg: &str) {
    println!("{msg}");
}

/// Everything `skill apply` needs besides the state and the SSM parameters.
#[derive(Debug, Clone)]
pub struct ApplyParams {
    pub name: String,
    pub locale: String,
    pub countries: Vec<String>,
    pub privacy_url: Option<String>,
    pub vendor_id: Option<String>,
    /// Adopt this existing skill instead of creating one
    pub skill_id: Option<String>,
    pub beta_testers: Vec<String>,
    pub example_phrases: Vec<String>,
    pub summary: String,
    pub description: String,
    pub testing: String,
}

impl ApplyParams {
    /// Defaults of `infra/modules/skill/main.tf`.
    pub fn new(name: &str) -> Self {
        ApplyParams {
            name: name.into(),
            locale: "de-DE".into(),
            countries: vec!["DE".into()],
            privacy_url: None,
            vendor_id: None,
            skill_id: None,
            beta_testers: vec![],
            example_phrases: vec!["Alexa, schalte die Klimaanlage ein".into()],
            summary: "Control Home Assistant devices with Alexa".into(),
            description: "Private smart home skill that forwards Alexa requests to a Home \
                          Assistant instance through aws-hass-bridge."
                .into(),
            testing: "Private skill for a single household. No testing instructions.".into(),
        }
    }
}

/// Alexa endpoint region key of the Lambda's region; other regions get only the default endpoint.
pub fn endpoint_region(lambda_arn: &str) -> Option<&'static str> {
    let region = lambda_arn.split(':').nth(3)?;
    match region {
        r if r.starts_with("eu-") => Some("EU"),
        "us-east-1" => Some("NA"),
        "us-west-2" => Some("FE"),
        _ => None,
    }
}

/// The skill manifest, as rendered by `manifest.json.tftpl`. `icons` = (small, large) URIs;
/// `None` leaves the icon fields out (the create call, the import sets them).
pub fn manifest(p: &ApplyParams, lambda_arn: &str, icons: Option<(&str, &str)>) -> Value {
    let privacy = match &p.privacy_url {
        Some(u) if !u.is_empty() => json!({ p.locale.clone(): { "privacyPolicyUrl": u } }),
        _ => json!({}),
    };
    let mut locale = json!({
        "name": p.name,
        "summary": p.summary,
        "description": p.description,
        "examplePhrases": p.example_phrases,
    });
    if let Some((small, large)) = icons {
        locale["smallIconUri"] = json!(small);
        locale["largeIconUri"] = json!(large);
    }
    let mut smart_home = json!({
        "endpoint": { "uri": lambda_arn },
        "protocolVersion": "3",
    });
    if let Some(r) = endpoint_region(lambda_arn) {
        smart_home["regions"] = json!({ r: { "endpoint": { "uri": lambda_arn } } });
    }
    json!({
        "manifest": {
            "manifestVersion": "1.0",
            "publishingInformation": {
                "locales": { p.locale.clone(): locale },
                "isAvailableWorldwide": false,
                "distributionCountries": p.countries,
                "category": "SMART_HOME",
                "testingInstructions": p.testing,
            },
            "apis": { "smartHome": smart_home },
            "permissions": [ { "name": "alexa::async_event:write" } ],
            "privacyAndCompliance": {
                "allowsPurchases": false,
                "usesPersonalInfo": false,
                "isChildDirected": false,
                "isExportCompliant": true,
                "containsAds": false,
                "locales": privacy,
            }
        }
    })
}

/// `account_linking` of `infra/modules/skill/main.tf`, wrapped as the API wants it.
pub fn account_linking(lwa_client_id: &str, lwa_client_secret: &str) -> Value {
    json!({
        "accountLinkingRequest": {
            "type": "AUTH_CODE",
            "authorizationUrl": "https://www.amazon.com/ap/oa",
            "accessTokenUrl": "https://api.amazon.com/auth/o2/token",
            "clientId": lwa_client_id,
            "clientSecret": lwa_client_secret,
            // "profile" is rejected by LWA here ("unknown scope")
            "scopes": ["profile:user_id"],
            "accessTokenScheme": "HTTP_BASIC",
            "skipOnEnablement": false,
        }
    })
}

/// The LWA secrets from SSM and an access token for SMAPI.
struct Session {
    lwa_client_id: Secret,
    lwa_client_secret: Secret,
    token: Secret,
}

async fn session<T: Transport, H: Http>(setup: &Setup<T>, http: &H) -> Result<Session> {
    let need = |v: Option<Secret>, what: &str, hint: &str| {
        v.ok_or_else(|| anyhow!("SSM parameter {what} is missing: {hint}"))
    };
    let lwa_client_id = need(
        setup.get_param("lwa_client_id").await?,
        "lwa_client_id",
        "run aws-setup apply with --lwa-client-id",
    )?;
    let lwa_client_secret = need(
        setup.get_param("lwa_client_secret").await?,
        "lwa_client_secret",
        "run skill login first",
    )?;
    let refresh = need(
        setup.get_param("smapi_refresh_token").await?,
        "smapi_refresh_token",
        "run skill login first",
    )?;
    let token = lwa::access_token(http, &lwa_client_id, &lwa_client_secret, &refresh)
        .await
        .context("getting an SMAPI access token")?;
    say("LWA access token obtained");
    Ok(Session {
        lwa_client_id,
        lwa_client_secret,
        token,
    })
}

// ---------------------------------------------------------------------------------- login

/// Where `login-url` keeps the random `state` until `login` checks it.
pub fn login_file(state_path: &Path) -> std::path::PathBuf {
    state_path.with_extension("login.json")
}

/// Creates the authorization URL and remembers the state (mode 0600).
pub fn login_url(state_path: &Path, client_id: &str, redirect_uri: &str) -> Result<String> {
    let state = crate::fsutil::random_hex(16)?;
    crate::fsutil::write_secret(
        &login_file(state_path),
        json!({ "state": state }).to_string().as_bytes(),
    )?;
    Ok(lwa::login_url(client_id, redirect_uri, &state))
}

/// Exchanges the code from the redirect address for a refresh token and stores it, together
/// with the LWA client secret, in SSM.
pub async fn login<T: Transport, H: Http>(
    setup: &mut Setup<T>,
    http: &H,
    state_path: &Path,
    client_id: Option<&str>,
    client_secret: Secret,
    redirect_uri: &str,
    redirect_url: &str,
) -> Result<()> {
    let file = login_file(state_path);
    let text = std::fs::read_to_string(&file)
        .with_context(|| format!("{} (run skill login-url first)", file.display()))?;
    let state = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v["state"].as_str().map(String::from))
        .ok_or_else(|| anyhow!("{} is not a login file", file.display()))?;
    let client_id = resolve_client_id(setup, client_id).await?;
    if !lwa::state_matches(redirect_url, &state) {
        bail!(
            "the state in the address does not match the one from login-url; start again with login-url"
        );
    }
    // single use: a code or state must not be tried twice
    let _ = std::fs::remove_file(&file);
    let code = lwa::code_from_redirect(redirect_url, &state)?;
    let refresh = lwa::exchange_code(http, &client_id, &client_secret, &code, redirect_uri).await?;
    say("refresh token obtained");
    setup
        .put_secret_params(&SecretParams {
            smapi_refresh_token: Some(refresh),
            lwa_client_secret: Some(client_secret),
            ..SecretParams::default()
        })
        .await?;
    Ok(())
}

/// Stores an existing SMAPI refresh token (e.g. from the ASK CLI or an older setup) instead of
/// a browser login. The token must belong to the security profile whose id is in SSM; it is
/// checked by fetching one access token before anything is stored.
pub async fn import_token<T: Transport, H: Http>(
    setup: &mut Setup<T>,
    http: &H,
    client_secret: Secret,
    refresh_token: Secret,
) -> Result<()> {
    let client_id = resolve_client_id(setup, None)
        .await
        .context("run aws-setup apply with --lwa-client-id first")?;
    lwa::access_token(
        http,
        &Secret::new(client_id),
        &client_secret,
        &refresh_token,
    )
    .await
    .context("the refresh token does not work with this security profile")?;
    say("refresh token accepted by Login with Amazon");
    setup
        .put_secret_params(&SecretParams {
            smapi_refresh_token: Some(refresh_token),
            lwa_client_secret: Some(client_secret),
            ..SecretParams::default()
        })
        .await
}

/// The LWA client id: the one in SSM (`aws-setup apply --lwa-client-id`), checked against
/// `given`; either may be missing but not both.
pub async fn resolve_client_id<T: Transport>(
    setup: &Setup<T>,
    given: Option<&str>,
) -> Result<String> {
    let stored = setup.get_param("lwa_client_id").await?;
    match (stored, given) {
        (Some(s), Some(g)) if s.expose() != g => bail!(
            "--client-id differs from the lwa_client_id stored in SSM by aws-setup apply; use the same security profile"
        ),
        (Some(s), _) => Ok(s.expose().to_string()),
        (None, Some(g)) => Ok(g.to_string()),
        (None, None) => bail!("no LWA client id: pass --client-id (SSM has no lwa_client_id)"),
    }
}

// ---------------------------------------------------------------------------------- apply

async fn wait_manifest<H: Http>(api: &Smapi<'_, H>, skill_id: &str) -> Result<()> {
    wait_manifest_with(api, skill_id, false).await
}

/// With `lenient`, a FAILED manifest or a timeout is a warning (right after create the Lambda
/// permission cannot exist yet, so the endpoint check usually fails).
async fn wait_manifest_with<H: Http>(
    api: &Smapi<'_, H>,
    skill_id: &str,
    lenient: bool,
) -> Result<()> {
    for _ in 0..MANIFEST_TRIES {
        let r = api
            .expect(
                "status poll",
                "GET",
                &format!("/v1/skills/{skill_id}/status?resource=manifest"),
                None,
                &[200],
            )
            .await?;
        let v = r.json();
        let last = &v["manifest"]["lastUpdateRequest"];
        let state = last["status"].as_str().unwrap_or("UNKNOWN");
        say(&format!("manifest status: {state}"));
        match state {
            "SUCCEEDED" => return Ok(()),
            "FAILED" => {
                let msgs: Vec<&str> = last["errors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e["message"].as_str())
                    .collect();
                let m = truncate(&msgs.join(" | "), 600);
                if lenient {
                    say(&format!(
                        "WARNING manifest update failed (expected before the Lambda permission exists): {m}"
                    ));
                    return Ok(());
                }
                bail!("manifest update failed: {m}");
            }
            _ => api.http.sleep(MANIFEST_POLL).await,
        }
    }
    if lenient {
        say("WARNING manifest update did not finish within 2 minutes");
        return Ok(());
    }
    bail!("manifest update did not finish within 2 minutes")
}

async fn pick_vendor<H: Http>(api: &Smapi<'_, H>, wanted: Option<&str>) -> Result<String> {
    if let Some(v) = wanted {
        return Ok(v.into());
    }
    let r = api
        .expect("vendor list", "GET", "/v1/vendors", None, &[200])
        .await?;
    let v = r.json();
    let ids: Vec<&str> = v["vendors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x["id"].as_str())
        .collect();
    match ids.as_slice() {
        [one] => Ok((*one).into()),
        [] => {
            bail!("this Amazon account has no developer vendor; create a developer account first")
        }
        many => bail!(
            "several vendors found, pick one with --vendor-id: {}",
            many.join(", ")
        ),
    }
}

/// A skill of this vendor whose smart home endpoint is our Lambda alias (an earlier run that
/// lost its answer, or a skill made by hand).
async fn find_existing<H: Http>(
    api: &Smapi<'_, H>,
    vendor: &str,
    lambda_arn: &str,
) -> Result<Option<String>> {
    let mut token: Option<String> = None;
    loop {
        let mut path = format!("/v1/skills?vendorId={vendor}");
        if let Some(t) = &token {
            path.push_str(&format!("&nextToken={}", crate::smapi::percent_encode(t)));
        }
        let r = api.expect("skill list", "GET", &path, None, &[200]).await?;
        let v = r.json();
        for sk in v["skills"].as_array().into_iter().flatten() {
            let Some(id) = sk["skillId"].as_str() else {
                continue;
            };
            // the summary lists the APIs; skip skills without a smart home API
            if let Some(apis) = sk["apis"].as_array()
                && !apis.iter().any(|a| a == "smartHome")
            {
                continue;
            }
            let m = api
                .call(
                    "GET",
                    &format!("/v1/skills/{id}/stages/development/manifest"),
                    None,
                )
                .await?;
            if m.status == 200
                && m.json()["manifest"]["apis"]["smartHome"]["endpoint"]["uri"].as_str()
                    == Some(lambda_arn)
            {
                return Ok(Some(id.into()));
            }
        }
        match v["nextToken"]
            .as_str()
            .filter(|_| v["isTruncated"] != json!(false))
        {
            Some(t) => token = Some(t.into()),
            None => return Ok(None),
        }
    }
}

/// Returns the skill id and whether it was created now.
async fn create_skill<H: Http>(
    api: &Smapi<'_, H>,
    p: &ApplyParams,
    lambda_arn: &str,
) -> Result<(String, bool)> {
    let vendor = pick_vendor(api, p.vendor_id.as_deref()).await?;
    if let Some(id) = find_existing(api, &vendor, lambda_arn).await? {
        say(&format!(
            "adopted existing skill {id} (its endpoint is this Lambda alias)"
        ));
        return Ok((id, false));
    }
    // no icon fields: the package import sets them
    let m = manifest(p, lambda_arn, None);
    let body = json!({ "vendorId": vendor, "manifest": m["manifest"] });
    let r = api
        .expect_once("create skill", "POST", "/v1/skills", Some(&body), &[202])
        .await
        .map_err(|e| anyhow!("{e} (if the skill was created, check the developer console and rerun with --skill-id)"))?;
    let id = r.json()["skillId"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| anyhow!("create skill: no skillId in the answer"))?;
    Ok((id, true))
}

fn import_errors(r: &Resp) -> String {
    let v = r.json();
    let mut out: Vec<&str> = Vec::new();
    for res in v["skill"]["resources"].as_array().into_iter().flatten() {
        for e in res["errors"].as_array().into_iter().flatten() {
            out.extend(e["message"].as_str());
        }
    }
    for e in v["errors"].as_array().into_iter().flatten() {
        out.extend(e["message"].as_str());
    }
    truncate(&out.join(" | "), 600)
}

async fn import_package<H: Http>(
    api: &Smapi<'_, H>,
    skill_id: &str,
    p: &ApplyParams,
    lambda_arn: &str,
) -> Result<()> {
    let skill_json = manifest(
        p,
        lambda_arn,
        Some((package::SMALL_ICON_URI, package::LARGE_ICON_URI)),
    );
    let zip = package::skill_package(&skill_json);
    let up = api
        .expect(
            "package upload URL",
            "POST",
            "/v1/skills/uploads",
            None,
            &[200, 201],
        )
        .await?;
    let upload_url = up.json()["uploadUrl"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| anyhow!("package upload URL: none in the answer"))?;
    // the presigned URL carries its own authorization: no Authorization header here. The
    // content type is the one curl --data-binary sent in scripts/smapi.sh.
    let put = smapi::send_retry(api.http, || smapi::Req {
        method: "PUT",
        url: upload_url.clone(),
        headers: vec![(
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        )],
        body: zip.clone(),
    })
    .await?;
    if put.status != 200 {
        bail!("package upload: unexpected HTTP {}", put.status);
    }
    let r = api
        .expect_once(
            "package import",
            "POST",
            &format!("/v1/skills/{skill_id}/imports"),
            Some(&json!({ "location": upload_url })),
            &[202],
        )
        .await?;
    let import = r
        .header("location")
        .map(String::from)
        .ok_or_else(|| anyhow!("package import: no Location header"))?;
    say("package import accepted");
    let mut last = String::from("IN_PROGRESS");
    let mut resp = None;
    for _ in 0..IMPORT_TRIES {
        api.http.sleep(IMPORT_POLL).await;
        let r = api
            .expect("package import status", "GET", &import, None, &[200])
            .await?;
        last = r.json()["status"].as_str().unwrap_or("UNKNOWN").to_string();
        resp = Some(r);
        if last != "IN_PROGRESS" {
            break;
        }
    }
    if last != "SUCCEEDED" {
        let detail = resp.as_ref().map(import_errors).unwrap_or_default();
        bail!("package import {last}: {detail}");
    }
    say("manifest and icons imported");
    wait_manifest(api, skill_id).await
}

async fn store_messaging_credentials<T: Transport, H: Http>(
    setup: &mut Setup<T>,
    api: &Smapi<'_, H>,
    skill_id: &str,
) -> Result<()> {
    let r = api
        .expect(
            "skill credentials",
            "GET",
            &format!("/v1/skills/{skill_id}/credentials"),
            None,
            &[200],
        )
        .await?;
    let v = r.json();
    let get = |k: &str| {
        v["skillMessagingCredentials"][k]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(Secret::new)
            .ok_or_else(|| anyhow!("skill credentials: {k} missing"))
    };
    let (id, secret) = (get("clientId")?, get("clientSecret")?);
    setup
        .put_secret_params(&SecretParams {
            event_client_id: Some(id),
            event_client_secret: Some(secret),
            ..SecretParams::default()
        })
        .await?;
    say("skill messaging credentials stored in SSM");
    Ok(())
}

async fn beta_test<H: Http>(api: &Smapi<'_, H>, skill_id: &str, testers: &[String]) -> Result<()> {
    let base = format!("/v1/skills/{skill_id}/betaTest");
    let r = api.call("POST", &base, None).await?;
    match r.status {
        200 | 201 | 204 => say("beta test created"),
        409 => say("beta test exists"),
        s => bail!("beta test create: unexpected HTTP {s}"),
    }
    // add only testers that are not invited yet (adding an existing one returns 400)
    let ex = api.call("GET", &format!("{base}/testers"), None).await?;
    if ex.status != 200 {
        say(&format!(
            "WARNING could not list beta testers (HTTP {}); continuing",
            ex.status
        ));
    }
    let existing: Vec<String> = ex.json()["testers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["emailId"].as_str().map(str::to_lowercase))
        .collect();
    let mut missing: Vec<&String> = Vec::new();
    for t in testers.iter().filter(|t| !t.is_empty()) {
        let l = t.to_lowercase();
        if !existing.contains(&l) && !missing.iter().any(|m| m.to_lowercase() == l) {
            missing.push(t);
        }
    }
    if missing.is_empty() {
        say("beta testers already invited");
    } else {
        let body = json!({ "testers": missing.iter().map(|e| json!({ "emailId": e })).collect::<Vec<_>>() });
        let r = api
            .call_once("POST", &format!("{base}/testers/add"), Some(&body))
            .await
            .map_err(|e| anyhow!("add testers: {e}; the outcome is unknown, rerun to check"))?;
        let msg = r.messages(300).to_lowercase();
        match r.status {
            200 | 204 => say(&format!("beta testers added: {}", missing.len())),
            400 if msg.contains("already") => say("beta testers already invited"),
            s if s >= 500 => bail!("add testers: HTTP {s}; the outcome is unknown, rerun to check"),
            s => bail!("add testers: unexpected HTTP {s}: {}", r.messages(300)),
        }
    }
    let r = api.call("POST", &format!("{base}/start"), None).await?;
    match r.status {
        200 | 202 | 204 => say("beta test started"),
        409 => say("beta test already running"),
        400 => say(&format!(
            "WARNING beta test not started: {}",
            r.messages(600)
        )),
        s => bail!("beta test start: unexpected HTTP {s}"),
    }
    Ok(())
}

/// Creates or updates the skill: create (once), Lambda permission, package import, messaging
/// credentials to SSM, account linking, optional beta test. Idempotent; a re-run reuses the
/// skill id of the state.
pub async fn apply<T: Transport, H: Http>(
    setup: &mut Setup<T>,
    http: &H,
    p: &ApplyParams,
) -> Result<()> {
    let lambda_arn = setup
        .lambda_alias_arn()
        .ok_or_else(|| anyhow!("the state has no Lambda alias; run aws-setup apply first"))?;
    let s = session(setup, http).await?;
    let api = Smapi::new(http, s.token.clone());
    let skill_id = match (setup.skill_id(), p.skill_id.as_deref()) {
        (Some(id), Some(wanted)) if id != wanted => bail!(
            "the state already has skill {id}; delete it first (skill delete) or drop --skill-id"
        ),
        (Some(id), _) => {
            let m = api
                .call(
                    "GET",
                    &format!("/v1/skills/{id}/stages/development/manifest"),
                    None,
                )
                .await?;
            if m.status != 200 {
                bail!(
                    "skill {id} of the state cannot be read (HTTP {}); if it was dropped or deleted, \
                     run `skill delete --yes` (clears skill_id) and apply again",
                    m.status
                );
            }
            say(&format!("skill {id} (from the state)"));
            id
        }
        (None, Some(id)) => {
            let m = api
                .call(
                    "GET",
                    &format!("/v1/skills/{id}/stages/development/manifest"),
                    None,
                )
                .await?;
            if m.status != 200 {
                bail!(
                    "--skill-id {id}: the skill cannot be read (HTTP {})",
                    m.status
                );
            }
            if m.json()["manifest"]["apis"]["smartHome"]["endpoint"]["uri"].as_str()
                != Some(lambda_arn.as_str())
            {
                say(
                    "WARNING the skill's smart home endpoint is not this Lambda alias; the import will change it",
                );
            }
            setup.set_skill_id(Some(id))?;
            say(&format!("skill {id} adopted (--skill-id)"));
            id.into()
        }
        (None, None) => {
            // Amazon validates the Lambda trigger when the skill is created and drops a new skill
            // whose first manifest fails; the real permission needs the skill id, so a temporary
            // one without it bridges the gap (removed again after grant_skill below)
            setup.grant_bootstrap().await?;
            let r = async {
                let (id, created) = create_skill(&api, p, &lambda_arn).await?;
                // record it before anything else can fail: a re-run must not create a second skill
                setup.set_skill_id(Some(&id))?;
                if created {
                    say(&format!("skill created: {id}"));
                    wait_manifest_with(&api, &id, true).await?;
                }
                Ok::<_, anyhow::Error>(id)
            }
            .await;
            match r {
                Ok(id) => id,
                Err(e) => {
                    // never leave an invoke right without skill id behind
                    if let Err(r) = setup.revoke_bootstrap().await {
                        say(&format!(
                            "WARNING could not remove the temporary permission AlexaSmartHomeBootstrap: {r:#}"
                        ));
                    }
                    return Err(e);
                }
            }
        }
    };
    // the import validates the endpoint, which needs the invoke permission first
    let granted = setup.grant_skill(&skill_id).await;
    let revoked = setup.revoke_bootstrap().await;
    if granted.is_err() {
        if let Err(r) = &revoked {
            say(&format!(
                "WARNING could not remove the temporary permission AlexaSmartHomeBootstrap: {r:#}"
            ));
        }
        return granted;
    }
    revoked?;
    import_package(&api, &skill_id, p, &lambda_arn).await?;
    store_messaging_credentials(setup, &api, &skill_id).await?;

    let body = account_linking(s.lwa_client_id.expose(), s.lwa_client_secret.expose());
    api.expect(
        "account linking update",
        "PUT",
        &format!("/v1/skills/{skill_id}/stages/development/accountLinkingClient"),
        Some(&body),
        &[200, 204],
    )
    .await?;
    say("account linking updated");

    if !p.beta_testers.is_empty() {
        beta_test(&api, &skill_id, &p.beta_testers).await?;
    }
    say(&format!("skill {skill_id} updated"));
    Ok(())
}

// ---------------------------------------------------------------------------------- status / delete

/// Read-only report; returns the number of problems.
pub async fn status<T: Transport, H: Http>(setup: &Setup<T>, http: &H) -> Result<usize> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let (bad, warnings) = status_at(setup, http, now).await?;
    for w in warnings {
        println!("{w}");
    }
    Ok(bad)
}

/// Days left of the beta test below which `status` warns.
const BETA_WARN_DAYS: i64 = 14;

/// Seconds since the epoch of an ISO 8601 timestamp (`2026-12-30T10:00:00.000Z`, offset allowed;
/// a bare date counts as midnight UTC). No date crate in the tree, so this is done by hand.
fn parse_iso(s: &str) -> Option<i64> {
    let (date, rest) = s.split_once(['T', ' ']).unwrap_or((s, ""));
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    if !(1..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&day)
        || d.next().is_some()
    {
        return None;
    }
    // days since 1970-01-01 (Howard Hinnant's algorithm)
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let (mut secs, mut offset) = (0, 0);
    if !rest.is_empty() {
        let (time, off) = match rest.find(['Z', '+', '-']) {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let mut t = time.split(':');
        let h: i64 = t.next()?.parse().ok()?;
        let mi: i64 = t.next().map_or(Some(0), |v| v.parse().ok())?;
        let sec: f64 = t.next().map_or(Some(0.0), |v| v.parse().ok())?;
        if !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0.0..61.0).contains(&sec) {
            return None;
        }
        secs = h * 3600 + mi * 60 + sec as i64;
        if let Some(sign) = off.chars().next().filter(|c| *c != 'Z') {
            let digits: String = off[1..].chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() < 2 {
                return None;
            }
            let oh: i64 = digits[..2].parse().ok()?;
            let om: i64 = digits.get(2..4).map_or(Some(0), |v| v.parse().ok())?;
            if oh > 23 || om > 59 {
                return None;
            }
            offset = (oh * 3600 + om * 60) * if sign == '-' { -1 } else { 1 };
        }
    }
    Some(days * 86_400 + secs - offset)
}

/// Warning for a beta test expiry date, `None` when plenty of time is left or it cannot be read.
fn beta_expiry_warning(expiry: &str, now: i64) -> Option<String> {
    let at = parse_iso(expiry)?;
    let date = expiry.get(..10).unwrap_or(expiry);
    if at <= now {
        return Some(format!("WARNING: beta test expired on {date}"));
    }
    let left = at - now;
    (left < BETA_WARN_DAYS * 86_400).then(|| {
        let days = (left + 86_399) / 86_400;
        let unit = if days == 1 { "day" } else { "days" };
        format!("WARNING: beta test expires in {days} {unit} ({date}); testers lose access then")
    })
}

/// `status` with an explicit "now" (seconds since the epoch) for tests.
async fn status_at<T: Transport, H: Http>(
    setup: &Setup<T>,
    http: &H,
    now: i64,
) -> Result<(usize, Vec<String>)> {
    let Some(skill_id) = setup.skill_id() else {
        println!("PROBLEM  no skill in the state (run skill apply)");
        return Ok((1, vec![]));
    };
    let s = session(setup, http).await?;
    let api = Smapi::new(http, s.token.clone());
    let mut bad = 0;
    let mut warnings: Vec<String> = Vec::new();
    let mut line = |ok: bool, text: String| {
        if ok {
            println!("ok       {text}");
        } else {
            bad += 1;
            println!("PROBLEM  {text}");
        }
    };
    let r = api
        .call(
            "GET",
            &format!("/v1/skills/{skill_id}/status?resource=manifest"),
            None,
        )
        .await?;
    let st = r.json()["manifest"]["lastUpdateRequest"]["status"]
        .as_str()
        .unwrap_or("UNKNOWN")
        .to_string();
    line(
        r.status == 200 && st == "SUCCEEDED",
        format!("skill {skill_id}: manifest {st} (HTTP {})", r.status),
    );
    let r = api
        .call(
            "GET",
            &format!("/v1/skills/{skill_id}/stages/development/accountLinkingClient"),
            None,
        )
        .await?;
    let v = r.json();
    let configured = r.status == 200
        && v["accountLinkingResponse"]["clientId"]
            .as_str()
            .is_some_and(|c| !c.is_empty());
    line(
        configured,
        if configured {
            "account linking configured".into()
        } else {
            format!("account linking not configured (HTTP {})", r.status)
        },
    );
    let r = api
        .call("GET", &format!("/v1/skills/{skill_id}/betaTest"), None)
        .await?;
    match r.status {
        200 => {
            let v = r.json();
            let expiry = v["expiryDate"].as_str().unwrap_or("");
            let shown = if expiry.is_empty() {
                String::new()
            } else {
                format!(", expires {expiry}")
            };
            line(
                true,
                format!(
                    "beta test: {}{shown}",
                    v["status"].as_str().unwrap_or("UNKNOWN")
                ),
            );
            if let Some(w) = beta_expiry_warning(expiry, now) {
                warnings.push(w);
            }
        }
        404 => line(true, "beta test: none".into()),
        s => line(false, format!("beta test: unexpected HTTP {s}")),
    }
    match setup.bootstrap_present().await {
        Ok(true) => warnings.push(
            "WARNING: temporary permission AlexaSmartHomeBootstrap is still present; run `skill apply` again or remove it"
                .into(),
        ),
        Ok(false) => {}
        Err(e) => warnings.push(format!(
            "WARNING: could not read the Lambda policy: {e:#}"
        )),
    }
    Ok((bad, warnings))
}

/// Deletes the skill (only with `yes`) and clears the skill id in the state.
pub async fn delete<T: Transport, H: Http>(
    setup: &mut Setup<T>,
    http: &H,
    yes: bool,
) -> Result<()> {
    let Some(skill_id) = setup.skill_id() else {
        say("no skill in the state, nothing to delete");
        return Ok(());
    };
    say(&format!(
        "this deletes skill {skill_id} in the developer console (linked accounts, beta test and \
         discovered Alexa devices of this skill stop working) and clears it from the state; the \
         Lambda permission and the SSM parameters stay"
    ));
    if !yes {
        say("nothing was done; repeat the command with --yes to delete the skill");
        return Ok(());
    }
    let s = session(setup, http).await?;
    let api = Smapi::new(http, s.token.clone());
    let r = api
        .call("DELETE", &format!("/v1/skills/{skill_id}"), None)
        .await?;
    match r.status {
        200 | 204 => say("skill deleted"),
        404 => say("the skill does not exist (anymore)"),
        st => {
            let m = r.messages(300);
            bail!("delete skill: unexpected HTTP {st} {m}");
        }
    }
    setup.set_skill_id(None)
}
