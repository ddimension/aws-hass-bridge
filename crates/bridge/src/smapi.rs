//! `smapi-login`: one-time Login with Amazon authorization-code flow for the Alexa Skill
//! Management API. Writes the refresh token to a file.

use crate::fsutil::{random_hex, write_secret};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const SCOPES: &str = "alexa%3A%3Aask%3Askills%3Areadwrite%20alexa%3A%3Aask%3Amodels%3Areadwrite%20alexa%3A%3Aask%3Askills%3Atest";
const TOKEN_URL: &str = "https://api.amazon.com/auth/o2/token";
const WAIT: Duration = Duration::from_secs(300);

pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(v) => {
                        out.push(v);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}/cb")
}

pub fn authorize_url(client_id: &str, port: u16, state: &str) -> String {
    format!(
        "https://www.amazon.com/ap/oa?client_id={}&scope={SCOPES}&response_type=code&redirect_uri={}&state={}",
        percent_encode(client_id),
        percent_encode(&redirect_uri(port)),
        percent_encode(state)
    )
}

/// What a request line means for the callback listener.
#[derive(Debug, PartialEq)]
pub enum Callback {
    /// Valid callback with the authorization code.
    Code(String),
    /// Not our callback (other path, wrong or missing state): ignore.
    Ignore,
    /// Amazon reported an error.
    Denied(String),
}

/// Parses `GET /cb?code=..&state=.. HTTP/1.1`.
pub fn parse_callback(request_line: &str, expected_state: &str) -> Callback {
    let mut parts = request_line.split_whitespace();
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Callback::Ignore;
    };
    let Some((path, query)) = target.split_once('?') else {
        return Callback::Ignore;
    };
    if path != "/cb" {
        return Callback::Ignore;
    }
    let (mut code, mut state, mut error) = (None, None, None);
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = percent_decode(v);
        match k {
            "code" => code = Some(v),
            "state" => state = Some(v),
            "error" => error = Some(v),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Callback::Ignore;
    }
    if let Some(e) = error {
        return Callback::Denied(e);
    }
    match code {
        Some(c) if !c.is_empty() => Callback::Code(c),
        _ => Callback::Ignore,
    }
}

async fn serve(stream: &mut TcpStream, state: &str) -> Result<Callback> {
    let mut buf = vec![0u8; 8192];
    let mut len = 0;
    loop {
        let n = stream.read(&mut buf[len..]).await?;
        len += n;
        if n == 0 || buf[..len].windows(2).any(|w| w == b"\r\n") || len == buf.len() {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf[..len]);
    let line = text.lines().next().unwrap_or("");
    let result = parse_callback(line, state);
    let (status, body) = match result {
        Callback::Code(_) => (
            "200 OK",
            "<html><body><p>Done, you can close this tab.</p></body></html>",
        ),
        Callback::Denied(_) => (
            "400 Bad Request",
            "<html><body><p>Login was denied. See the terminal.</p></body></html>",
        ),
        Callback::Ignore => ("404 Not Found", "<html><body>not found</body></html>"),
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
    Ok(result)
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        match tokio::time::timeout(Duration::from_secs(5), serve(&mut stream, state)).await {
            Ok(Ok(Callback::Code(c))) => return Ok(c),
            Ok(Ok(Callback::Denied(e))) => bail!("Amazon denied the login: {e}"),
            _ => {}
        }
    }
}

pub async fn run(
    client_id: &str,
    client_secret: &str,
    out: &Path,
    port: u16,
    http: &reqwest::Client,
) -> Result<()> {
    let state = random_hex(16)?;
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("cannot listen on 127.0.0.1:{port}"))?;
    println!(
        "Open this URL in a browser and log in:\n\n{}\n",
        authorize_url(client_id, port, &state)
    );
    println!(
        "Waiting up to 5 minutes for the redirect to {} ...",
        redirect_uri(port)
    );
    let code = tokio::time::timeout(WAIT, wait_for_code(&listener, &state))
        .await
        .map_err(|_| anyhow!("timed out waiting for the login"))??;
    drop(listener);

    let resp = http
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", redirect_uri(port).as_str()),
        ])
        .send()
        .await
        .map_err(|e| anyhow!("token request: {}", e.without_url()))?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        bail!(
            "token endpoint answered HTTP {status} ({})",
            body["error"].as_str().unwrap_or("no error code")
        );
    }
    let refresh = body["refresh_token"]
        .as_str()
        .ok_or_else(|| anyhow!("response has no refresh_token"))?;
    write_secret(out, refresh.as_bytes())?;
    println!("refresh token written to {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url() {
        let u = authorize_url("amzn1.application-oa2-client.abc", 9090, "s1");
        assert_eq!(
            u,
            "https://www.amazon.com/ap/oa?client_id=amzn1.application-oa2-client.abc&scope=alexa%3A%3Aask%3Askills%3Areadwrite%20alexa%3A%3Aask%3Amodels%3Areadwrite%20alexa%3A%3Aask%3Askills%3Atest&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A9090%2Fcb&state=s1"
        );
    }

    #[test]
    fn callback_parsing() {
        let p = |l| parse_callback(l, "st");
        assert_eq!(
            p("GET /cb?code=ANc%2Bx&state=st HTTP/1.1"),
            Callback::Code("ANc+x".into())
        );
        assert_eq!(
            p("GET /cb?state=st&code=abc HTTP/1.1"),
            Callback::Code("abc".into())
        );
        assert_eq!(p("GET /cb?code=abc&state=other HTTP/1.1"), Callback::Ignore);
        assert_eq!(p("GET /cb?code=abc HTTP/1.1"), Callback::Ignore);
        assert_eq!(p("GET /favicon.ico HTTP/1.1"), Callback::Ignore);
        assert_eq!(p("POST /cb?code=abc&state=st HTTP/1.1"), Callback::Ignore);
        assert_eq!(p("GET /cb?code=&state=st HTTP/1.1"), Callback::Ignore);
        assert_eq!(
            p("GET /cb?error=access_denied&state=st HTTP/1.1"),
            Callback::Denied("access_denied".into())
        );
        assert_eq!(p(""), Callback::Ignore);
    }

    #[test]
    fn percent() {
        assert_eq!(percent_decode("a%2Fb%zz%"), "a/b%zz%");
        assert_eq!(percent_encode("http://x:1/cb"), "http%3A%2F%2Fx%3A1%2Fcb");
    }
}
