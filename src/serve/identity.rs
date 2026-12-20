//! The server's self-signed certificate and key, owner-only under the config dir's `authority/`. Clients pin the certificate's fingerprint, so its names don't matter.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

use super::tls::{fingerprint_of, provider};
use crate::lock::{self, Lock};
use crate::platform::{self, Create};

const CERT: &str = "cert.pem";
const KEY: &str = "key.pem";
const LOCK: &str = "identity.lock";

pub struct Identity {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    pub fingerprint: [u8; 32],
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Identity {
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        platform::create_private_dir_all(dir)
            .with_context(|| format!("create {}", dir.display()))?;
        let _lock = lock(dir)?;
        match (dir.join(CERT).exists(), dir.join(KEY).exists()) {
            (true, true) => {}
            (false, false) => make(dir)?,
            (true, false) => bail!(lone(dir, CERT, KEY)),
            (false, true) => bail!(lone(dir, KEY, CERT)),
        }
        let cert = CertificateDer::from_pem_file(dir.join(CERT)).context("read the certificate")?;
        let key = PrivateKeyDer::from_pem_file(dir.join(KEY)).context("read the key")?;
        Ok(Identity {
            fingerprint: fingerprint_of(&cert),
            cert,
            key,
        })
    }

    pub fn server_config(&self) -> Result<Arc<ServerConfig>> {
        let config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert.clone()], self.key.clone_key())?;
        Ok(Arc::new(config))
    }
}

/// Two first starts at once, `serve` and `authority pair`, would each rename half a pair into place without it.
fn lock(dir: &Path) -> Result<Lock> {
    let path = dir.join(LOCK);
    let file = lock::open(&path).with_context(|| format!("open {}", path.display()))?;
    Lock::wait(file, lock::BRIEF).with_context(|| format!("lock {}", path.display()))
}

fn lone(dir: &Path, kept: &str, lost: &str) -> String {
    let failed_start = dir.join(lost).with_extension("pem.tmp").exists();
    let remedy = match failed_start {
        true => format!(
            "{lost}.tmp beside it marks a failed first start; remove {kept} and the .pem.tmp files for a new certificate"
        ),
        false => "restore it, or remove both for a new certificate".to_string(),
    };
    format!(
        "{} holds {kept} but not {lost}; {remedy}, which every paired device must pin again",
        dir.display()
    )
}

/// Both halves are down before either is renamed, so only a crash between the renames leaves a lone file.
fn make(dir: &Path) -> Result<()> {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec!["localhost".to_string()])?;
    let key = write_temp(&dir.join(KEY), signing_key.serialize_pem().as_bytes())?;
    let cert = write_temp(&dir.join(CERT), cert.pem().as_bytes())?;
    for (temp, name) in [(key, KEY), (cert, CERT)] {
        let path = dir.join(name);
        std::fs::rename(&temp, &path).with_context(|| format!("create {}", path.display()))?;
    }
    sync_dir(dir)
}

/// The renames are durable only once the directory holding them is synced.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(windows)]
fn sync_dir(_: &Path) -> Result<()> {
    Ok(())
}

/// Writes `path`'s owner-only temporary twin, synced, and returns its path.
fn write_temp(path: &Path, bytes: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    let temp = path.with_extension("pem.tmp");
    let mut options = OpenOptions::new();
    options.write(true).truncate(true);
    let mut file = platform::open_with_mode(&mut options, &temp, 0o600, Create::IfMissing)
        .with_context(|| format!("create {}", temp.display()))?;
    platform::set_mode(&temp, 0o600)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(temp)
}
