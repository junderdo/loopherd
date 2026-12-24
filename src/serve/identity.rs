//! The server's self-signed certificate and key, owner-only under the config dir's `authority/`. Clients pin the certificate's fingerprint, so its names don't matter.

use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tempfile::TempPath;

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
            (true, false) => bail!(lone(dir, CERT, KEY)?),
            (false, true) => bail!(lone(dir, KEY, CERT)?),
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

fn lone(dir: &Path, kept: &str, lost: &str) -> Result<String> {
    // Binaries from before unique temporary names left this one.
    let fixed = format!("{lost}.tmp");
    let temp = match dir.join(&fixed).exists() {
        true => Some(fixed),
        false => temps(dir, lost)?.into_iter().next(),
    };
    let remedy = match temp {
        Some(temp) => format!(
            "{temp} beside it marks a failed first start; remove {kept} and the .tmp files for a new certificate"
        ),
        None => "restore it, or remove both for a new certificate".to_string(),
    };
    Ok(format!(
        "{} holds {kept} but not {lost}; {remedy}, which every paired device must pin again",
        dir.display()
    ))
}

/// The names in `dir` that `write_temp` gave `name`'s temporary files, never an older binary's `<name>.tmp`.
fn temps(dir: &Path, name: &str) -> Result<Vec<String>> {
    let read = || format!("read {}", dir.display());
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(read)? {
        let file = entry.with_context(read)?.file_name();
        let unique = file.to_str().and_then(|file| {
            file.strip_prefix(name)?
                .strip_prefix('.')?
                .strip_suffix(".tmp")
        });
        if unique.is_some_and(|unique| !unique.is_empty()) {
            found.extend(file.into_string().ok());
        }
    }
    Ok(found)
}

/// Both halves are down before either is renamed, so only a crash between the renames leaves a lone file.
fn make(dir: &Path) -> Result<()> {
    // The lock is held, so these are a killed start's, and one holds a key.
    for temp in [temps(dir, KEY)?, temps(dir, CERT)?].concat() {
        let path = dir.join(temp);
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    }
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec!["localhost".to_string()])?;
    let key = write_temp(dir, KEY, signing_key.serialize_pem().as_bytes())?;
    let cert = write_temp(dir, CERT, cert.pem().as_bytes())?;
    // Kept from here, so a failed second rename leaves the temp that tells `lone` which case it is.
    for (temp, name) in [(key.keep()?, KEY), (cert.keep()?, CERT)] {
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

/// Writes `name`'s owner-only temporary twin, synced and closed, under a name no other process holds.
fn write_temp(dir: &Path, name: &str, bytes: &[u8]) -> Result<TempPath> {
    use std::io::Write;
    let mut temp = tempfile::Builder::new()
        .prefix(&format!("{name}."))
        .suffix(".tmp")
        .make_in(dir, |temp| {
            platform::open_with_mode(OpenOptions::new().write(true), temp, 0o600, Create::New)
        })
        .with_context(|| format!("create a file beside {}", dir.join(name).display()))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    Ok(temp.into_temp_path())
}
