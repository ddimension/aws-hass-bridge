//! Login with Amazon: authorization URL, code exchange and refresh for the SMAPI token.
//! The user logs in with a browser on any machine and pastes the final address back.

use super::smapi::{Http, Req, send_with};
use crate::aws::Secret;
use crate::smapi::{percent_decode, percent_encode};
use anyhow::{Result, anyhow, bail};
use serde_json::Value;

pub const TOKEN_URL: &str = "https://api.amazon.com/auth/o2/token";
const AUTH_URL: &str = "https://www.amazon.com/ap/oa";
const SCOPES: &[&str] = &[
    "alexa::ask:skills:readwrite",
    "alexa::ask:models:readwrite",
    "alexa::ask:skills:test",
];

pub fn login_url(client_id: &str, redirect_uri: &str, state: &str) -> String {
    format!(
        "{AUTH_URL}?client_id={}&scope={}&response_type=code&redirect_uri={}&state={}",
        percent_encode(client_id),
        percent_encode(&SCOPES.join(" ")),
        percent_encode(redirect_uri),
        percent_encode(state)
    )
}

/// Whether the `state` parameter of the address equals `expected`.
pub fn state_matches(redirect_url: &str, expected: &str) -> bool {
    redirect_url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or_default())
        .is_some_and(|q| {
            q.split('&').any(|p| {
                p.split_once('=')
                    .is_some_and(|(k, v)| k == "state" && percent_decode(v) == expected)
            })
        })
}

/// Takes the address the browser ended on and returns the authorization code. The `state` must
/// be the one `login-url` created; LWA errors are reported with `error` / `error_description` only.
pub fn code_from_redirect(redirect_url: &str, expected_state: &str) -> Result<String> {
    let query = redirect_url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or_default())
        .ok_or_else(|| anyhow!("the address has no query string (?code=...&state=...)"))?;
    let (mut code, mut state, mut error, mut desc) = (None, None, None, None);
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = percent_decode(v);
        match k {
            "code" => code = Some(v),
            "state" => state = Some(v),
            "error" => error = Some(v),
            "error_description" => desc = Some(v),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        bail!(
            "the state in the address does not match the one from login-url; start again with login-url"
        );
    }
    if let Some(e) = error {
        bail!(
            "Login with Amazon denied the login: {e}{}",
            desc.map(|d| format!(" ({d})")).unwrap_or_default()
        );
    }
    code.filter(|c| !c.is_empty())
        .ok_or_else(|| anyhow!("the address has no code parameter"))
}

fn form(pairs: &[(&str, &str)]) -> Vec<u8> {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
        .into_bytes()
}

async fn token_request<H: Http>(
    http: &H,
    pairs: &[(&str, &str)],
    retry_ambiguous: bool,
) -> Result<Value> {
    let body = form(pairs);
    let r = send_with(
        http,
        || Req {
            method: "POST",
            url: TOKEN_URL.into(),
            headers: vec![(
                "content-type".into(),
                "application/x-www-form-urlencoded".into(),
            )],
            body: body.clone(),
        },
        retry_ambiguous,
    )
    .await?;
    let v = r.json();
    if r.status != 200 {
        // only the documented error fields: the answer must not echo anything else
        let field = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        bail!(
            "Login with Amazon refused the request (HTTP {}): {} {}",
            r.status,
            field("error"),
            field("error_description")
        );
    }
    Ok(v)
}

/// Authorization code -> refresh token.
pub async fn exchange_code<H: Http>(
    http: &H,
    client_id: &str,
    client_secret: &Secret,
    code: &str,
    redirect_uri: &str,
) -> Result<Secret> {
    let v = token_request(
        http,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("client_secret", client_secret.expose()),
        ],
        false, // the code is single use
    )
    .await?;
    v["refresh_token"]
        .as_str()
        .map(Secret::new)
        .ok_or_else(|| anyhow!("Login with Amazon returned no refresh token"))
}

/// Refresh token -> access token.
pub async fn access_token<H: Http>(
    http: &H,
    client_id: &Secret,
    client_secret: &Secret,
    refresh_token: &Secret,
) -> Result<Secret> {
    let v = token_request(
        http,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.expose()),
            ("client_id", client_id.expose()),
            ("client_secret", client_secret.expose()),
        ],
        true,
    )
    .await?;
    v["access_token"]
        .as_str()
        .map(Secret::new)
        .ok_or_else(|| anyhow!("Login with Amazon returned no access token"))
}
