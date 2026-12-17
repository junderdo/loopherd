//! The authority's trust: the pending pairing code in `pairing.json` and the paired devices in `devices.json`, both under the config dir's `authority/`. Each file holds SHA-256 hashes, never a code or token, and is read on every request so a revoked device stops at once.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::identity::hex;
use crate::lock::{self, Lock};
use crate::platform;

/// How long a pairing code stays good.
pub const CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);
const MAX_DEVICE_NAME: usize = 64;

pub struct Trust {
    dir: PathBuf,
}

#[derive(Default, Deserialize, Serialize)]
struct Store {
    #[serde(default)]
    devices: Vec<Device>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub token_sha256: String,
    /// RFC 3339, UTC.
    #[serde(default)]
    pub paired_at: String,
}

#[derive(Deserialize, Serialize)]
struct Pending {
    code_sha256: String,
    /// Seconds since the Unix epoch.
    expires_at: u64,
}

/// Why a pairing was refused, as `docs/protocol.md`'s error codes name it.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    BadDeviceName,
    BadCode,
    DeviceExists,
}

impl Trust {
    pub fn at(dir: PathBuf) -> Self {
        Trust { dir }
    }

    /// The name of the device `token` was issued to, if it is still paired.
    pub fn authorize(&self, token: &str) -> Result<Option<String>> {
        let wanted = token_sha256(token);
        Ok(self
            .store()?
            .devices
            .into_iter()
            .find(|device| device.token_sha256.eq_ignore_ascii_case(&wanted))
            .map(|device| device.name))
    }

    /// Makes a new pairing code, good once until [`CODE_LIFETIME`] after `now`, replacing any pending one.
    pub fn issue(&self, now: SystemTime) -> Result<String> {
        let _held = self.lock()?;
        let code = new_code();
        let pending = Pending {
            code_sha256: code_sha256(&canonical(&code).expect("a new code reads back")),
            expires_at: unix_seconds(now + CODE_LIFETIME),
        };
        write_private(&self.pairing_file(), &serde_json::to_string(&pending)?)?;
        Ok(code)
    }

    /// Trades the pending `code` for a new token paired as `device`; the code is spent only when it pairs.
    pub fn redeem(
        &self,
        code: &str,
        device: &str,
        now: SystemTime,
    ) -> Result<Result<String, Refused>> {
        if !is_device_name(device) {
            return Ok(Err(Refused::BadDeviceName));
        }
        let _held = self.lock()?;
        let Some(pending) = self.pending()? else {
            return Ok(Err(Refused::BadCode));
        };
        if unix_seconds(now) >= pending.expires_at {
            self.spend_code()?;
            return Ok(Err(Refused::BadCode));
        }
        let matches = canonical(code).is_some_and(|code| code_sha256(&code) == pending.code_sha256);
        if !matches {
            return Ok(Err(Refused::BadCode));
        }
        let mut store = self.store()?;
        if store.devices.iter().any(|d| d.name == device) {
            return Ok(Err(Refused::DeviceExists));
        }
        let token = new_token();
        store.devices.push(Device {
            name: device.to_string(),
            token_sha256: token_sha256(&token),
            paired_at: humantime::format_rfc3339_seconds(now).to_string(),
        });
        self.save(&store)?;
        self.spend_code()?;
        Ok(Ok(token))
    }

    /// The paired devices, oldest pairing first.
    pub fn devices(&self) -> Result<Vec<Device>> {
        Ok(self.store()?.devices)
    }

    /// Unpairs `device`; false when no device has that name. Its token stops working at once.
    pub fn revoke(&self, device: &str) -> Result<bool> {
        let _held = self.lock()?;
        let mut store = self.store()?;
        let before = store.devices.len();
        store.devices.retain(|d| d.name != device);
        if store.devices.len() == before {
            return Ok(false);
        }
        self.save(&store)?;
        Ok(true)
    }

    fn pending(&self) -> Result<Option<Pending>> {
        let Some(text) = read_if_present(&self.pairing_file())? else {
            return Ok(None);
        };
        let pending = serde_json::from_str(&text)
            .with_context(|| format!("parse {}", self.pairing_file().display()))?;
        Ok(Some(pending))
    }

    fn spend_code(&self) -> Result<()> {
        match std::fs::remove_file(self.pairing_file()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", self.pairing_file().display()))
            }
            _ => Ok(()),
        }
    }

    fn store(&self) -> Result<Store> {
        let Some(text) = read_if_present(&self.devices_file())? else {
            return Ok(Store::default());
        };
        serde_json::from_str(&text)
            .with_context(|| format!("parse {}", self.devices_file().display()))
    }

    fn save(&self, store: &Store) -> Result<()> {
        write_private(&self.devices_file(), &serde_json::to_string_pretty(store)?)
    }

    fn lock(&self) -> Result<Lock> {
        platform::create_private_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        let path = self.dir.join("trust.lock");
        let file = lock::open(&path).with_context(|| format!("open {}", path.display()))?;
        Lock::wait(file, lock::BRIEF).with_context(|| format!("lock {}", path.display()))
    }

    fn devices_file(&self) -> PathBuf {
        self.dir.join("devices.json")
    }

    fn pairing_file(&self) -> PathBuf {
        self.dir.join("pairing.json")
    }
}

pub fn token_sha256(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn code_sha256(canonical: &str) -> String {
    hex(&Sha256::digest(canonical.as_bytes()))
}

fn new_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the system's random source");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// 1 to 64 ASCII letters, digits, `-`, `_` or `.`, starting with a letter or digit.
pub fn is_device_name(name: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    name.len() <= MAX_DEVICE_NAME
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(allowed)
}

fn unix_seconds(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn read_if_present(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Replaces `path` whole, so a reader never sees half a file, with one only its owner reads.
pub fn write_private(path: &Path, text: &str) -> Result<()> {
    let written = || format!("write {}", path.display());
    let dir = path.parent().context("a file with no directory")?;
    platform::create_private_dir_all(dir).with_context(written)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).with_context(written)?;
    platform::set_mode(temp.path(), 0o600).with_context(written)?;
    temp.write_all(text.as_bytes()).with_context(written)?;
    temp.as_file().sync_all().with_context(written)?;
    temp.persist(path).with_context(written)?;
    Ok(())
}

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 16;

/// A fresh pairing code: 80 random bits as Crockford base32, in groups of four.
pub fn new_code() -> String {
    let mut bytes = [0u8; 10];
    getrandom::fill(&mut bytes).expect("the system's random source");
    let bits = bytes.iter().fold(0u128, |acc, &b| acc << 8 | u128::from(b));
    let chars: Vec<char> = (0..CODE_LEN)
        .map(|i| CROCKFORD[(bits >> (5 * (CODE_LEN - 1 - i)) & 31) as usize] as char)
        .collect();
    chars
        .chunks(4)
        .map(|group| group.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// `code` as Crockford decoding reads it, hyphens dropped; `None` if it isn't a code.
pub fn canonical(code: &str) -> Option<String> {
    let read: Option<String> = code
        .chars()
        .filter(|&c| c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'I' | 'L' => Some('1'),
            'O' => Some('0'),
            c if c.is_ascii() && CROCKFORD.contains(&(c as u8)) => Some(c),
            _ => None,
        })
        .collect();
    read.filter(|read| read.len() == CODE_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_reads_as_crockford_does_ignoring_case_and_hyphens() {
        assert_eq!(
            canonical("7k2m-qx9d-4rtw-h0bz").as_deref(),
            Some("7K2MQX9D4RTWH0BZ")
        );
        assert_eq!(
            canonical("ilo0-0000-0000-0000").as_deref(),
            Some("1100000000000000")
        );
    }

    #[test]
    fn a_code_of_the_wrong_length_or_outside_the_alphabet_is_no_code() {
        assert_eq!(canonical("7K2M-QX9D-4RTW-H0B"), None);
        assert_eq!(canonical("7K2M-QX9D-4RTW-H0BZZ"), None);
        assert_eq!(canonical("7K2M-QX9D-4RTW-H0BU"), None);
        assert_eq!(canonical("7K2M QX9D 4RTW H0BZ"), None);
    }

    #[test]
    fn a_new_code_is_sixteen_crockford_characters_in_groups_of_four() {
        let code = new_code();
        let groups: Vec<&str> = code.split('-').collect();
        assert_eq!(groups.len(), 4, "{code}");
        assert!(groups.iter().all(|g| g.len() == 4), "{code}");
        assert_eq!(canonical(&code), Some(code.replace('-', "")));
        assert_ne!(new_code(), code);
    }
}
