//! The HTTP/1.1 the authority speaks: a request head read byte by byte, so a WebSocket's first frame is never consumed, and JSON replies.

use std::io::{self, Read, Write};
use std::time::Instant;

use serde_json::{Value, json};

const MAX_HEAD: usize = 16 * 1024;
/// The largest pairing body, which anyone may send.
pub const PAIR_BODY: usize = 4 * 1024;
/// The largest request body from a paired phone: a message of 4,000 characters, each escaped, and room around it.
pub const REQUEST_BODY: usize = 32 * 1024;

pub struct Head {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub fn read_head(stream: &mut impl Read, deadline: Instant) -> io::Result<Head> {
    let mut raw = Vec::new();
    while !raw.ends_with(b"\r\n\r\n") {
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "request head too slow",
            ));
        }
        if raw.len() >= MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request head too long",
            ));
        }
        let mut byte = [0u8];
        if stream.read(&mut byte)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        raw.push(byte[0]);
    }
    let mut slots = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut slots);
    parsed
        .parse(&raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Head {
        method: parsed.method.unwrap_or_default().to_string(),
        path: parsed.path.unwrap_or_default().to_string(),
        headers: parsed
            .headers
            .iter()
            .map(|h| {
                (
                    h.name.to_string(),
                    String::from_utf8_lossy(h.value).into_owned(),
                )
            })
            .collect(),
    })
}

/// The body `Content-Length` announces; refuses one over `max` bytes.
pub fn read_body(stream: &mut impl Read, head: &Head, max: usize) -> io::Result<Vec<u8>> {
    let length = match head.header("Content-Length") {
        Some(length) => length
            .trim()
            .parse::<usize>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        None => 0,
    };
    if length > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request body too long",
        ));
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    Ok(body)
}

pub fn bearer_token(head: &Head) -> Option<&str> {
    let value = head.header("Authorization")?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty()).then_some(token)
}

/// The `Sec-WebSocket-Key` of a well-formed upgrade request, if it is one.
pub fn websocket_key(head: &Head) -> Option<String> {
    let upgrades = head.header("Upgrade")?.eq_ignore_ascii_case("websocket");
    let connection = head.header("Connection")?;
    let names_upgrade = connection
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    let version = head.header("Sec-WebSocket-Version")? == "13";
    let key = head.header("Sec-WebSocket-Key")?;
    (upgrades && names_upgrade && version).then(|| key.to_string())
}

pub fn reply_json(stream: &mut impl Write, status: u16, body: &Value) {
    let text = body.to_string();
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason(status),
        text.len()
    );
    let mut reply = head.into_bytes();
    reply.extend_from_slice(text.as_bytes());
    let _ = stream.write_all(&reply);
    let _ = stream.flush();
}

/// A page asset, under a policy that loads nothing but this origin's own files.
pub fn reply_asset(stream: &mut impl Write, content_type: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
         Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut reply = head.into_bytes();
    reply.extend_from_slice(body.as_bytes());
    let _ = stream.write_all(&reply);
    let _ = stream.flush();
}

/// The percent-decoded value of `name` in a query string such as `since=…&x=1`.
pub fn query_value(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| percent_decode(value))
}

pub fn reply_switching(stream: &mut impl Write, key: &str) {
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.flush();
}

/// A request refused before any upgrade: its HTTP status and a JSON `code`, as `docs/protocol.md` lists.
pub struct Failure {
    status: u16,
    code: &'static str,
    message: String,
}

impl Failure {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Failure {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn send(&self, stream: &mut impl Write) {
        let body = json!({ "code": self.code, "message": self.message });
        reply_json(stream, self.status, &body);
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        405 => "Method Not Allowed",
        401 => "Unauthorized",
        403 => "Forbidden",
        409 => "Conflict",
        429 => "Too Many Requests",
        404 => "Not Found",
        426 => "Upgrade Required",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

/// Undoes `%XX` escapes; `None` for a broken escape or bytes that aren't UTF-8.
pub fn percent_decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let digits = [bytes.next()?, bytes.next()?];
        let hex = std::str::from_utf8(&digits).ok()?;
        out.push(u8::from_str_radix(hex, 16).ok()?);
    }
    String::from_utf8(out).ok()
}
