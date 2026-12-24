//! A very small HTTP/1.1 layer for the setup UI: one request per connection (`Connection: close`),
//! GET and POST with `application/x-www-form-urlencoded`, body limit 64 KiB.

use crate::smapi::percent_decode;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const MAX_BODY: usize = 64 * 1024;
const MAX_HEAD: usize = 16 * 1024;
/// The Supervisor's ingress proxy.
const INGRESS_PROXY: Ipv4Addr = Ipv4Addr::new(172, 30, 32, 2);

#[derive(Debug, PartialEq, Eq)]
pub enum HttpError {
    BadRequest(&'static str),
    TooLarge,
    Closed,
}

#[derive(Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    /// Lowercase names
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Only the ingress proxy and the local host may talk to the UI.
pub fn allowed_peer(ip: IpAddr) -> bool {
    let v4 = match ip {
        IpAddr::V4(v) => v,
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(m) => m,
            None => return false,
        },
    };
    v4 == INGRESS_PROXY || v4 == Ipv4Addr::LOCALHOST
}

/// `a=1&b=x+y%21` -> map (last value wins).
pub fn parse_form(text: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for pair in text.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        m.insert(percent_decode(k), percent_decode(v));
    }
    m
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn form(&self) -> HashMap<String, String> {
        parse_form(&String::from_utf8_lossy(&self.body))
    }

    /// Prefix for links: the `X-Ingress-Path` header if it is a plain path, else empty (no
    /// trailing slash). Anything odd is ignored, so the header cannot inject markup or a host.
    pub fn base(&self) -> String {
        let Some(p) = self.header("x-ingress-path") else {
            return String::new();
        };
        let p = p.trim_end_matches('/');
        let ok = p.starts_with('/')
            && !p.starts_with("//")
            && !p.contains("//")
            && !p.contains("..")
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'));
        if ok { p.to_string() } else { String::new() }
    }
}

/// Parses the request line and the headers (everything before the blank line).
pub fn parse_head(head: &[u8]) -> Result<Request, HttpError> {
    let text = std::str::from_utf8(head).map_err(|_| HttpError::BadRequest("head is not UTF-8"))?;
    let mut lines = text.split("\r\n");
    let line = lines.next().unwrap_or_default();
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpError::BadRequest("bad request line"));
    };
    if !version.starts_with("HTTP/1.") || method.is_empty() || !target.starts_with('/') {
        return Err(HttpError::BadRequest("bad request line"));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = Vec::new();
    for l in lines.filter(|l| !l.is_empty()) {
        let (k, v) = l
            .split_once(':')
            .ok_or(HttpError::BadRequest("bad header"))?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    Ok(Request {
        method: method.into(),
        path: path.into(),
        query: query.into(),
        headers,
        body: Vec::new(),
    })
}

fn find_blank(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Bytes already read plus the stream: the chunked decoder needs line and exact reads.
struct Buffered<'a, R> {
    r: &'a mut R,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Buffered<'_, R> {
    async fn fill(&mut self) -> Result<(), HttpError> {
        let mut chunk = [0u8; 4096];
        let n = self
            .r
            .read(&mut chunk)
            .await
            .map_err(|_| HttpError::Closed)?;
        if n == 0 {
            return Err(HttpError::BadRequest("incomplete body"));
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(())
    }

    /// One line without its CRLF (at most 1 KiB).
    async fn line(&mut self) -> Result<String, HttpError> {
        loop {
            if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let l = String::from_utf8_lossy(&self.buf[..i]).into_owned();
                self.buf.drain(..i + 2);
                return Ok(l);
            }
            if self.buf.len() > 1024 {
                return Err(HttpError::BadRequest("chunk line too long"));
            }
            self.fill().await?;
        }
    }

    async fn take(&mut self, n: usize) -> Result<Vec<u8>, HttpError> {
        while self.buf.len() < n {
            self.fill().await?;
        }
        Ok(self.buf.drain(..n).collect())
    }
}

/// `Transfer-Encoding: chunked` body: hex size (extensions after `;` ignored), data, CRLF, a
/// zero chunk, optional trailers. The total is limited to `MAX_BODY`.
async fn read_chunked<R: AsyncRead + Unpin>(b: &mut Buffered<'_, R>) -> Result<Vec<u8>, HttpError> {
    let mut body = Vec::new();
    loop {
        let line = b.line().await?;
        let size = line.split(';').next().unwrap_or_default().trim();
        if size.is_empty() || size.len() > 8 || !size.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(HttpError::BadRequest("bad chunk size"));
        }
        let n =
            usize::from_str_radix(size, 16).map_err(|_| HttpError::BadRequest("bad chunk size"))?;
        if n == 0 {
            break;
        }
        if body.len() + n > MAX_BODY {
            return Err(HttpError::TooLarge);
        }
        body.extend_from_slice(&b.take(n).await?);
        if !b.line().await?.is_empty() {
            return Err(HttpError::BadRequest("missing CRLF after chunk"));
        }
    }
    // trailers up to the blank line
    for _ in 0..100 {
        if b.line().await?.is_empty() {
            return Ok(body);
        }
    }
    Err(HttpError::BadRequest("too many trailers"))
}

/// Header names plus the framing headers' values, for the debug log (no cookies or tokens).
pub fn describe_headers(req: &Request) -> String {
    let names: Vec<&str> = req.headers.iter().map(|(k, _)| k.as_str()).collect();
    format!(
        "headers [{}], transfer-encoding={:?}, content-length={:?}",
        names.join(", "),
        req.header("transfer-encoding"),
        req.header("content-length")
    )
}

pub async fn read_request<R: AsyncRead + Unpin>(r: &mut R) -> Result<Request, HttpError> {
    let mut buf: Vec<u8> = Vec::new();
    let end = loop {
        if let Some(i) = find_blank(&buf) {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err(HttpError::BadRequest("head too large"));
        }
        let mut chunk = [0u8; 4096];
        let n = r.read(&mut chunk).await.map_err(|_| HttpError::Closed)?;
        if n == 0 {
            return Err(if buf.is_empty() {
                HttpError::Closed
            } else {
                HttpError::BadRequest("incomplete request")
            });
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let mut req = parse_head(&buf[..end])?;
    let te: Vec<&str> = req
        .headers
        .iter()
        .filter(|(k, _)| k == "transfer-encoding")
        .map(|(_, v)| v.as_str())
        .collect();
    let cl: Vec<&str> = req
        .headers
        .iter()
        .filter(|(k, _)| k == "content-length")
        .map(|(_, v)| v.as_str())
        .collect();
    if !te.is_empty() && !cl.is_empty() {
        return Err(HttpError::BadRequest(
            "both Transfer-Encoding and Content-Length",
        ));
    }
    if cl.len() > 1 {
        return Err(HttpError::BadRequest("duplicate Content-Length"));
    }
    let mut rest = Buffered {
        r,
        buf: buf[end + 4..].to_vec(),
    };
    if !te.is_empty() {
        if te.len() > 1 || !te[0].eq_ignore_ascii_case("chunked") {
            return Err(HttpError::BadRequest("unsupported Transfer-Encoding"));
        }
        req.body = read_chunked(&mut rest).await?;
        return Ok(req);
    }
    let len = match cl.first() {
        None => 0,
        Some(v) if !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()) => v
            .parse::<usize>()
            .map_err(|_| HttpError::BadRequest("bad Content-Length"))?,
        Some(_) => return Err(HttpError::BadRequest("bad Content-Length")),
    };
    if len > MAX_BODY {
        return Err(HttpError::TooLarge);
    }
    req.body = rest.take(len).await?;
    Ok(req)
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn html(status: u16, body: String) -> Self {
        Response {
            status,
            content_type: "text/html; charset=utf-8",
            headers: vec![],
            body: body.into_bytes(),
        }
    }

    pub fn text(status: u16, body: &str) -> Self {
        Response {
            status,
            content_type: "text/plain; charset=utf-8",
            headers: vec![],
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn redirect(location: &str) -> Self {
        Response {
            status: 303,
            content_type: "text/plain; charset=utf-8",
            headers: vec![("Location".into(), location.into())],
            body: Vec::new(),
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            303 => "See Other",
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            413 => "Payload Too Large",
            _ => "Internal Server Error",
        };
        let mut out = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\
             Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: same-origin\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'\r\n",
            self.status,
            self.content_type,
            self.body.len()
        );
        for (k, v) in &self.headers {
            // never let a value split the header block
            if !k.contains(['\r', '\n']) && !v.contains(['\r', '\n']) {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}
