//! Paired devices, read from `devices.json` on every request so a revoked one stops at once. The file holds each token's SHA-256, never the token.

use std::io;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::identity::hex;

pub struct Devices {
    path: PathBuf,
}

#[derive(Deserialize)]
struct Store {
    #[serde(default)]
    devices: Vec<Device>,
}

#[derive(Deserialize)]
struct Device {
    name: String,
    token_sha256: String,
}

impl Devices {
    pub fn at(path: PathBuf) -> Self {
        Devices { path }
    }

    pub fn authorize(&self, token: &str) -> Result<Option<String>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("read {}", self.path.display())),
        };
        let store: Store = serde_json::from_str(&text)
            .with_context(|| format!("parse {}", self.path.display()))?;
        let wanted = token_sha256(token);
        Ok(store
            .devices
            .into_iter()
            .find(|device| device.token_sha256.eq_ignore_ascii_case(&wanted))
            .map(|device| device.name))
    }
}

pub fn token_sha256(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}
