//! The server's self-signed certificate and key, owner-only under the config dir's `authority/`. Clients pin the certificate's fingerprint, so its names don't matter.

use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::ServerConfig;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use sha2::{Digest, Sha256};

use crate::platform::{self, Create};

const CERT: &str = "cert.pem";
const KEY: &str = "key.pem";

pub struct Identity {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    pub fingerprint: [u8; 32],
}

/// The ring provider as the default, but without rustls' post-quantum hybrid groups, which this pin doesn't need.
#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub fn fingerprint_of(der: &[u8]) -> [u8; 32] {
    Sha256::digest(der).into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Identity {
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        platform::create_private_dir_all(dir)
            .with_context(|| format!("create {}", dir.display()))?;
        if !dir.join(CERT).exists() || !dir.join(KEY).exists() {
            make(dir)?;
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

fn make(dir: &Path) -> Result<()> {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec!["localhost".to_string()])?;
    write_owner_only(&dir.join(KEY), signing_key.serialize_pem().as_bytes())?;
    write_owner_only(&dir.join(CERT), cert.pem().as_bytes())
}

fn write_owner_only(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = OpenOptions::new();
    options.write(true).truncate(true);
    let mut file = platform::open_with_mode(&mut options, path, 0o600, Create::IfMissing)
        .with_context(|| format!("create {}", path.display()))?;
    file.write_all(bytes)?;
    platform::set_mode(path, 0o600)?;
    Ok(())
}
