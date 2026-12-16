//! A `HerdLog` reached over the authority's TLS socket. It accepts only the certificate whose fingerprint it was paired with.
#![cfg_attr(not(test), allow(dead_code))] // No production caller until a laptop reaches a remote authority.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::client::ClientHandshake;
use tungstenite::{HandshakeError, Message, WebSocket};

use super::identity::{fingerprint_of, provider};
use crate::herd_log::{Appended, Event, HerdLog, LogError, Snapshot};

const IO_TIMEOUT: Duration = Duration::from_secs(30);

pub struct RemoteLog {
    addr: SocketAddr,
    token: String,
    tls: Arc<ClientConfig>,
}

type Stream = StreamOwned<ClientConnection, TcpStream>;
type Socket = WebSocket<Stream>;

impl RemoteLog {
    pub fn new(addr: SocketAddr, pin: [u8; 32], token: impl Into<String>) -> Result<Self> {
        let provider = provider();
        let verifier = Arc::new(Pinned {
            fingerprint: pin,
            provider: provider.clone(),
        });
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Ok(RemoteLog {
            addr,
            token: token.into(),
            tls: Arc::new(tls),
        })
    }

    fn tls_stream(&self) -> Result<Stream, LogError> {
        let tcp = TcpStream::connect(self.addr).map_err(transport)?;
        tcp.set_read_timeout(Some(IO_TIMEOUT)).map_err(transport)?;
        tcp.set_write_timeout(Some(IO_TIMEOUT)).map_err(transport)?;
        let name = ServerName::try_from("localhost").map_err(transport)?;
        let conn = ClientConnection::new(self.tls.clone(), name).map_err(transport)?;
        Ok(StreamOwned::new(conn, tcp))
    }

    fn socket(&self, herd: &str) -> Result<Socket, LogError> {
        let mut request = format!("wss://{}{}", self.addr, log_path(herd))
            .into_client_request()
            .map_err(transport)?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {}", self.token)
                .parse()
                .map_err(transport)?,
        );
        let stream = self.tls_stream()?;
        let (socket, _) =
            tungstenite::client(request, stream).map_err(|e| handshake_error(e, herd, None))?;
        Ok(socket)
    }
}

impl HerdLog for RemoteLog {
    fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
        let mut socket = self.socket(herd)?;
        send(
            &mut socket,
            &json!({"type": "write", "write_id": write_id, "body": body}),
        )?;
        loop {
            let frame = expect(next(&mut socket)?, herd, Some(write_id))?;
            match frame["type"].as_str() {
                Some("ack") if frame["duplicate"] == json!(true) => {
                    return Ok(Appended::Duplicate(seq_of(&frame)?));
                }
                Some("ack") => return Ok(Appended::New(seq_of(&frame)?)),
                Some("event") => continue,
                _ => return Err(unexpected(&frame)),
            }
        }
    }

    fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
        let mut socket = self.socket(herd)?;
        send(&mut socket, &json!({"type": "follow", "cursor": cursor}))?;
        let mut events = Vec::new();
        loop {
            let frame = expect(next(&mut socket)?, herd, None)?;
            match frame["type"].as_str() {
                Some("event") => events.push(Event {
                    seq: seq_of(&frame)?,
                    write_id: text_of(&frame, "write_id")?,
                    body: frame["body"].clone(),
                }),
                Some("caught_up") => return Ok(events),
                _ => return Err(unexpected(&frame)),
            }
        }
    }

    fn snapshot(&self, herd: &str) -> Result<Snapshot, LogError> {
        let mut socket = self.socket(herd)?;
        send(&mut socket, &json!({"type": "snapshot"}))?;
        let frame = expect(next(&mut socket)?, herd, None)?;
        match frame["type"].as_str() {
            Some("snapshot") => Ok(Snapshot {
                cursor: frame["cursor"].as_u64().ok_or_else(|| unexpected(&frame))?,
                state: frame["state"].clone(),
            }),
            _ => Err(unexpected(&frame)),
        }
    }

    fn herds(&self) -> Result<Vec<String>, LogError> {
        let mut stream = self.tls_stream()?;
        let request = format!(
            "GET /v1/herds HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            self.addr, self.token
        );
        stream.write_all(request.as_bytes()).map_err(transport)?;
        let mut raw = Vec::new();
        match stream.read_to_end(&mut raw) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
            Err(e) => return Err(transport(e)),
        }
        let reply: Value = serde_json::from_slice(http_body(&raw)?).map_err(transport)?;
        if !raw.starts_with(b"HTTP/1.1 200") {
            return Err(error_of(&reply, "", None));
        }
        let herds = reply.get("herds").ok_or_else(|| unexpected(&reply))?;
        serde_json::from_value(herds.clone()).map_err(transport)
    }

    /// The socket doesn't carry compaction: a placement compacts its authority itself.
    fn compact(&self, _herd: &str, _through: u64) -> Result<(), LogError> {
        Err(LogError::Transport("compaction isn't on the socket".into()))
    }
}

fn log_path(herd: &str) -> String {
    let encoded: String = herd
        .bytes()
        .map(
            |byte| match byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                true => (byte as char).to_string(),
                false => format!("%{byte:02X}"),
            },
        )
        .collect();
    format!("/v1/herds/{encoded}/log")
}

fn send(socket: &mut Socket, frame: &Value) -> Result<(), LogError> {
    socket
        .send(Message::text(frame.to_string()))
        .map_err(transport)
}

fn next(socket: &mut Socket) -> Result<Value, LogError> {
    loop {
        match socket.read().map_err(transport)? {
            Message::Text(text) => return serde_json::from_str(text.as_str()).map_err(transport),
            Message::Close(_) => {
                return Err(LogError::Transport(
                    "the authority closed the socket".into(),
                ));
            }
            _ => continue,
        }
    }
}

/// The frame itself, or the error it carries, as the `LogError` the server meant.
fn expect(frame: Value, herd: &str, write_id: Option<&str>) -> Result<Value, LogError> {
    match frame["type"].as_str() {
        Some("error") => Err(error_of(&frame, herd, write_id)),
        _ => Ok(frame),
    }
}

fn error_of(frame: &Value, herd: &str, write_id: Option<&str>) -> LogError {
    let message = frame["message"].as_str().unwrap_or_default().to_string();
    let write_id = write_id.unwrap_or_default().to_string();
    match frame["code"].as_str().unwrap_or_default() {
        "bad_herd_name" => LogError::BadHerdName(herd.to_string()),
        "unknown_herd" => LogError::UnknownHerd(herd.to_string()),
        "bad_write_id" => LogError::BadWriteId(write_id),
        "write_id_reused" => LogError::WriteIdReused(write_id),
        "cursor_ahead" => LogError::CursorAhead {
            cursor: frame["cursor"].as_u64().unwrap_or_default(),
            head: frame["head"].as_u64().unwrap_or_default(),
        },
        "cursor_compacted" => LogError::CursorCompacted {
            cursor: frame["cursor"].as_u64().unwrap_or_default(),
            compacted: frame["compacted"].as_u64().unwrap_or_default(),
        },
        "internal" => LogError::Internal(message),
        code => LogError::Transport(format!("{code}: {message}")),
    }
}

fn handshake_error(
    error: HandshakeError<ClientHandshake<Stream>>,
    herd: &str,
    write_id: Option<&str>,
) -> LogError {
    match error {
        HandshakeError::Failure(tungstenite::Error::Http(response)) => {
            let body = response.body().as_deref().unwrap_or_default();
            match serde_json::from_slice::<Value>(body) {
                Ok(frame) => error_of(&frame, herd, write_id),
                Err(_) => LogError::Transport(format!("HTTP {}", response.status())),
            }
        }
        other => transport(other),
    }
}

fn seq_of(frame: &Value) -> Result<u64, LogError> {
    frame["seq"].as_u64().ok_or_else(|| unexpected(frame))
}

fn text_of(frame: &Value, key: &str) -> Result<String, LogError> {
    frame[key]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| unexpected(frame))
}

fn unexpected(frame: &Value) -> LogError {
    LogError::Transport(format!("unexpected frame {frame}"))
}

fn transport(e: impl std::fmt::Display) -> LogError {
    LogError::Transport(e.to_string())
}

/// The body of an HTTP response, after its head, or the whole of it if the head is broken.
fn http_body(raw: &[u8]) -> Result<&[u8], LogError> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| LogError::Transport("no HTTP head".into()))?;
    Ok(&raw[split + 4..])
}

#[derive(Debug)]
struct Pinned {
    fingerprint: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match fingerprint_of(end_entity) == self.fingerprint {
            true => Ok(ServerCertVerified::assertion()),
            false => Err(rustls::Error::General(
                "the server's certificate isn't the paired one".into(),
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
