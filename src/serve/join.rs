//! `loopherd authority join`: pair this machine with an authority, trusting its certificate through this machine's roots or pinning it to `--pin`, and point `config.toml` at it (D277, D370).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, ErrorKind, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::client::{Address, Certificate, Pairing, RemoteLog};
use super::identity::hex;
use super::trust::{Trust, is_device_name, write_private};
use crate::ledger::AgentRecord;

pub struct Join<'a> {
    pub url: &'a str,
    pub device: &'a str,
    pub config_dir: &'a Path,
    /// This machine's ledger.
    pub members: &'a BTreeMap<String, AgentRecord>,
    /// This machine hosts its herds on the authority, publishing them, rather than leaving them for another host.
    pub host: bool,
    /// `--pin`: the SHA-256 the authority's certificate must have, as 64 hex digits; without it the certificate must chain to a trusted root.
    pub pin: Option<&'a str>,
}

/// Pairs with the authority at `join.url`: checks its certificate against `join.pin`, or without one through this machine's roots, before reading the code from `input`, then writes the token to its own file, the URL, any pin and the device name to `authority/client.json`, and the URL to `config.toml`.
pub fn join(join: &Join, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    let config = join.config_dir.join("config.toml");
    let file = crate::config::read(&config)?;
    if !join.host
        && let Some(url) = crate::config::hosted_authority(&config)?
    {
        bail!(
            "this machine hosts its herds on {url} ([authority] in {}), so it doesn't join an authority; \
             pass --host to host them on the one you name",
            config.display()
        );
    }
    if join.host
        && let Some(url) = crate::config::joined_authority(&config)?
    {
        refuse_running_members(join.members, &url)?;
    }
    let label = match join.host {
        true => file.host.as_deref().unwrap_or(join.device),
        false => join.device,
    };
    if let Some(current) = host_label(Some(join.config_dir)).filter(|current| current != label) {
        let relabelled: Vec<&str> = (join.members.values())
            .filter(|r| !r.retired && r.host.as_deref() == Some(current.as_str()))
            .map(|r| r.name.as_str())
            .collect();
        if !relabelled.is_empty() {
            bail!(
                "joining as {label} would leave this machine's unretired members on {current} looking hosted elsewhere: {}; retire them, or join with --device {current}",
                relabelled.join(", ")
            );
        }
    }
    let live_herds = live_herds(join.members);
    if !join.host && !live_herds.is_empty() {
        bail!(
            "this machine has live embedded herds: {}; retire their members before joining an authority (D211)",
            live_herds.join(", ")
        );
    }
    let url = authority_url(join.url)?;
    let pin = join
        .pin
        .map(|pin| unhex(pin).context("--pin takes the certificate's sha256"))
        .transpose()?;
    if let Some(crate::config::AuthoritySetting::Serves(_)) = file.authority {
        bail!(
            "this machine serves an authority ([authority] in {}), so it doesn't join one",
            config.display()
        );
    }
    let earlier = match crate::config::hosted_authority(&config)? {
        Some(url) => Some(url),
        None => crate::config::joined_authority(&config)?,
    };
    if let Some(old) = earlier
        && old != url
    {
        writeln!(
            out,
            "this machine is joined to {old}; joining {url} replaces it"
        )?;
    }
    let kept = client(join.config_dir)
        .ok()
        .filter(|(client, _, _)| client.url == url)
        .map(|(_, certificate, _)| certificate);
    let pairing = Pairing::connect(Address::of_url(&url)?, pin)
        .with_context(|| format!("pair with the authority at {url}"))?;
    match pairing.certificate() {
        Certificate::Public => writeln!(
            out,
            "{url}'s certificate chains to a root this machine trusts"
        )?,
        Certificate::Pinned(_) => writeln!(out, "{url}'s certificate matches --pin")?,
    }
    match (kept, pairing.certificate()) {
        (Some(Certificate::Pinned(old)), Certificate::Public) => writeln!(
            out,
            "{url} was pinned to {}; now trusted through this machine's roots",
            hex(&old)
        )?,
        (Some(Certificate::Public), Certificate::Pinned(new)) => writeln!(
            out,
            "{url} was trusted through the roots; now pinned to {}",
            hex(&new)
        )?,
        _ => {}
    }
    write!(out, "pairing code: ")?;
    out.flush()?;
    let mut code = String::new();
    input
        .read_line(&mut code)
        .context("read the pairing code")?;
    let token = pairing
        .pair(code.trim(), join.device)
        .context("pair with the authority")?;
    let kept = KeptToken {
        url: url.clone(),
        device: join.device.to_string(),
        token,
    };
    let mut client = json!({ "url": url, "device": join.device });
    if let Some(pin) = pin {
        client["pin"] = json!(hex(&pin));
    }
    super::people::forget(join.config_dir)?;
    // First, so a join cut short between the two leaves a pairing that names another token, never one sent to the wrong authority.
    write_private(
        &token_file(join.config_dir),
        &serde_json::to_string_pretty(&kept)?,
    )?;
    write_private(
        &join.config_dir.join("authority").join("client.json"),
        &serde_json::to_string_pretty(&client)?,
    )?;
    match join.host {
        true => {
            crate::config::set_hosted_authority(&config, &url)?;
            writeln!(
                out,
                "joined {url} as {}, the host of this machine's herds; `loopherd host` publishes them",
                join.device
            )?;
        }
        false => {
            crate::config::set_joined_authority(&config, &url)?;
            crate::config::set_host(&config, join.device)?;
            writeln!(out, "joined {url} as {}", join.device)?;
        }
    }
    Ok(())
}

/// Fails while this machine, joined to `url`, runs members: it hosts either
/// those or herds of its own, and switching would leave no loop sending
/// theirs, whichever authority it joins next (D399).
fn refuse_running_members(members: &BTreeMap<String, AgentRecord>, url: &str) -> Result<()> {
    let running = members.values().filter(|record| !record.retired);
    let names: Vec<&str> = running.map(|record| record.name.as_str()).collect();
    if !names.is_empty() {
        bail!(
            "this machine runs members of {url}'s herds: {}; retire them before hosting its own herds",
            names.join(", ")
        );
    }
    Ok(())
}

/// The fix for a joined machine whose pairing doesn't work: `pair` prints the join with its `--pin` (D370).
pub const PAIR_AGAIN: &str = "pair again with the `loopherd authority join` command \
                              the host's `loopherd authority pair` prints";

/// This machine's pairing with the authority it joined, as [`join`] kept it.
pub struct Joined {
    pub url: String,
    pub device: String,
    /// Tells this authority apart from others joined before: its pin, or the SHA-256 of its URL when it has none.
    pub key: [u8; 32],
    pub log: RemoteLog,
}

/// What `client.json` keeps, which every member may read; `local.json` holds its token too.
#[derive(serde::Deserialize)]
pub(super) struct Client {
    pub url: String,
    device: String,
    /// In a `client.json`, from a `join` before the token had a file of its own (D452).
    token: Option<String>,
    pin: Option<String>,
}

/// The token's own file, naming the pairing it belongs to.
#[derive(serde::Serialize, serde::Deserialize)]
struct KeptToken {
    url: String,
    device: String,
    token: String,
}

/// The directory of `config_dir`'s that holds a paired machine's token and
/// that every sandbox hides (D452). A directory, since a deny on the file
/// alone would end in a running sandbox once `join` replaces it.
pub fn token_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("authority").join("private")
}

fn token_file(config_dir: &Path) -> PathBuf {
    token_dir(config_dir).join("token.json")
}

/// This process can't read the paired machine's token, as in every sandboxed member (D452).
#[derive(Debug, Clone)]
pub struct TokenHidden {
    file: PathBuf,
    url: String,
}

impl std::fmt::Display for TokenHidden {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "can't reach {}: a sandboxed member can't read this machine's token for it, in {}; \
             run this outside the sandbox",
            self.url,
            self.file.display()
        )
    }
}

impl std::error::Error for TokenHidden {}

/// The token of `client`, `config_dir`'s pairing. Fails as [`TokenHidden`] where a sandbox hides it.
pub(super) fn token(config_dir: &Path, client: &Client) -> Result<String> {
    if let Some(token) = &client.token {
        return Ok(token.clone());
    }
    let file = token_file(config_dir);
    let again = || format!("read {}; {PAIR_AGAIN}", file.display());
    let text = match std::fs::read_to_string(&file) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied || is_covered(&token_dir(config_dir)) => {
            let url = client.url.clone();
            return Err(TokenHidden { file, url }.into());
        }
        text => text.with_context(again)?,
    };
    let kept: KeptToken = serde_json::from_str(&text).with_context(again)?;
    if (&kept.url, &kept.device) != (&client.url, &client.device) {
        bail!(
            "{} holds {}'s token for {}, but this machine is paired as {} with {}; {PAIR_AGAIN}",
            file.display(),
            kept.device,
            kept.url,
            client.device,
            client.url
        );
    }
    Ok(kept.token)
}

/// Whether something is mounted over `dir`, as the Linux sandbox does with a directory it hides.
fn is_covered(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let device = |path: &Path| std::fs::metadata(path).map(|meta| meta.dev()).ok();
        let over = device(dir);
        over.is_some() && over != dir.parent().and_then(device)
    }
    #[cfg(windows)]
    {
        let _ = dir;
        false
    }
}

/// The device whose token `config_dir`'s `client.json` still holds, from a
/// `join` before the token had a file of its own, so every member could read it.
pub fn token_members_could_read(config_dir: &Path) -> Option<String> {
    let (client, _, _) = client(config_dir).ok()?;
    client.token.map(|_| client.device)
}

/// `config_dir`'s pairing, as [`join`] kept it, with the certificate it
/// trusts and the key telling the authority apart.
pub(super) fn client(config_dir: &Path) -> Result<(Client, Certificate, [u8; 32])> {
    let path = config_dir.join("authority").join("client.json");
    client_in(&path, PAIR_AGAIN)
}

/// The pairing kept in `path`, `fix` saying what to do when it can't be read.
fn client_in(path: &Path, fix: &str) -> Result<(Client, Certificate, [u8; 32])> {
    let again = || format!("read {}; {fix}", path.display());
    let text = std::fs::read_to_string(path).with_context(again)?;
    let client: Client = serde_json::from_str(&text).with_context(again)?;
    let (certificate, key) = match &client.pin {
        Some(pin) => {
            let pin = unhex(pin).with_context(again)?;
            (Certificate::Pinned(pin), pin)
        }
        None => (Certificate::Public, Sha256::digest(&client.url).into()),
    };
    Ok((client, certificate, key))
}

/// The authority `config_dir`'s `authority/client.json` pairs this machine with.
pub fn joined(config_dir: &Path) -> Result<Joined> {
    let (client, certificate, key) = client(config_dir)?;
    let token = token(config_dir, &client)?;
    reached(client, certificate, key, token)
}

fn reached(
    client: Client,
    certificate: Certificate,
    key: [u8; 32],
    token: String,
) -> Result<Joined> {
    let log = RemoteLog::new(Address::of_url(&client.url)?, certificate, token)?;
    Ok(Joined {
        url: client.url,
        device: client.device,
        key,
        log,
    })
}

/// The serving machine's own pairing with the `serve` it runs, which `serve`
/// keeps in `authority/local.json` from its start.
pub fn local(config_dir: &Path) -> Result<Joined> {
    let path = config_dir.join("authority").join(LOCAL);
    let start = "start `loopherd authority serve`";
    let (mut client, certificate, key) = client_in(&path, start)?;
    let token = (client.token.take())
        .with_context(|| format!("{} holds no token; {start}", path.display()))?;
    reached(client, certificate, key, token)
}

/// Pairs the serving machine's own CLI with the `serve` listening at
/// `address`, as `label`, and keeps the pairing in `dir`'s `local.json`.
pub(super) fn pair_local(
    trust: &Trust,
    dir: &Path,
    label: &str,
    address: SocketAddr,
    fingerprint: &[u8; 32],
) -> Result<()> {
    let (token, revoked) = trust.pair_local(label, std::time::SystemTime::now())?;
    if revoked {
        eprintln!(
            "loopherd: revoked the device paired as {label}: that is this machine's own name, \
             which its CLI's device takes; pair that device again under another"
        );
    }
    let local = json!({
        "url": format!("https://{address}"),
        "device": label,
        "token": token,
        "pin": hex(fingerprint),
    });
    write_private(&dir.join(LOCAL), &serde_json::to_string_pretty(&local)?)
}

/// Unpairs the serving machine's own CLI, for a `serve` with no label to pair it as.
pub(super) fn unpair_local(trust: &Trust, dir: &Path) -> Result<()> {
    trust.unpair_local()?;
    match std::fs::remove_file(dir.join(LOCAL)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", dir.join(LOCAL).display()))
        }
        _ => Ok(()),
    }
}

const LOCAL: &str = "local.json";

/// Whether `config_dir` holds the pairing `serve` makes for its own machine's CLI.
pub fn has_served(config_dir: &Path) -> bool {
    config_dir.join("authority").join(LOCAL).exists()
}

/// [`Joined::key`] of `config_dir`'s pairing, read without looking the authority up.
pub fn pairing_key(config_dir: &Path) -> Result<[u8; 32]> {
    client(config_dir).map(|(_, _, key)| key)
}

/// The URL in `config_dir`'s `authority/client.json`, if this machine holds a pairing.
pub fn paired_url(config_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_dir.join("authority").join("client.json")).ok()?;
    let client: serde_json::Value = serde_json::from_str(&text).ok()?;
    client["url"].as_str().map(str::to_string)
}

/// This machine's host label: `config.toml`'s `host`, else the device it
/// paired as, else its hostname; `None` when none of them reads.
pub fn host_label(config_dir: Option<&Path>) -> Option<String> {
    let configured = config_dir.and_then(|dir| {
        let file = crate::config::read(&dir.join("config.toml")).ok();
        file.and_then(|f| f.host).or_else(|| paired_device(dir))
    });
    configured.or_else(|| default_device_name().ok())
}

/// The device name in `config_dir`'s `authority/client.json`, if this machine holds a pairing.
pub fn paired_device(config_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_dir.join("authority").join("client.json")).ok()?;
    let client: serde_json::Value = serde_json::from_str(&text).ok()?;
    client["device"].as_str().map(str::to_string)
}

/// A SHA-256 from exactly 64 hex digits, either case.
fn unhex(text: &str) -> Result<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the pin {text:?} isn't 64 hex digits");
    }
    Ok(std::array::from_fn(|i| {
        u8::from_str_radix(&text[2 * i..2 * i + 2], 16).expect("checked hex digits")
    }))
}

/// This machine's hostname as a device name, its other characters turned to `-`.
pub fn default_device_name() -> Result<String> {
    let name: String = hostname()
        .unwrap_or_default()
        .chars()
        .map(|c| match c.is_ascii_alphanumeric() || "-_.".contains(c) {
            true => c,
            false => '-',
        })
        .take(64)
        .collect();
    match is_device_name(&name) {
        true => Ok(name),
        false => bail!("this machine's hostname makes no device name; pass --device <name>"),
    }
}

#[cfg(unix)]
fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into `buf`.
    let status = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if status != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..end].to_vec()).ok()
}

#[cfg(windows)]
fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// The herds with an unretired member in this ledger, sorted; a member in no herd is named on its own.
fn live_herds(ledger: &BTreeMap<String, AgentRecord>) -> Vec<String> {
    let live: BTreeSet<String> = ledger
        .values()
        .filter(|record| !record.retired)
        .map(|record| match &record.herd {
            Some(herd) => herd.clone(),
            None => format!("{} (no herd)", record.name),
        })
        .collect();
    live.into_iter().collect()
}

/// `url` as `https://<host>:<port>`: the authority's address, with no path.
pub fn authority_url(url: &str) -> Result<String> {
    let shape = || format!("name the authority as https://<host>:<port>, got {url:?}");
    let host_port = url
        .strip_prefix("https://")
        .with_context(shape)?
        .trim_end_matches('/');
    let (host, port) = host_port.rsplit_once(':').with_context(shape)?;
    let bare_ipv6 = host.contains(':') && !host.starts_with('[');
    if host.is_empty() || host.contains('/') || bare_ipv6 || port.parse::<u16>().is_err() {
        bail!(shape());
    }
    Ok(format!("https://{host_port}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::ledger::AgentRecord;

    fn member(name: &str, herd: Option<&str>, retired: bool) -> (String, AgentRecord) {
        let record = json!({
            "name": name, "pane_id": "p", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w", "prompt": null, "prompt_sent": true,
            "created": "2026-12-17T00:00:00Z", "retired": retired, "herd": herd,
        });
        (name.to_string(), serde_json::from_value(record).unwrap())
    }

    #[test]
    fn a_herd_is_live_while_a_member_of_it_is_unretired() {
        let ledger: BTreeMap<_, _> = [
            member("a1", Some("alpha"), false),
            member("a2", Some("alpha"), false),
            member("b1", Some("beta"), true),
            member("loner", None, false),
        ]
        .into();
        assert_eq!(live_herds(&ledger), ["alpha", "loner (no herd)"]);
    }

    #[test]
    fn a_machines_label_is_its_configured_host_else_the_device_it_paired_as() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("authority")).unwrap();
        std::fs::write(
            dir.path().join("authority/client.json"),
            r#"{"url": "https://desktop.lan:7443", "device": "laptop-2", "token": "t"}"#,
        )
        .unwrap();
        assert_eq!(host_label(Some(dir.path())).as_deref(), Some("laptop-2"));
        std::fs::write(dir.path().join("config.toml"), "host = \"laptop-3\"\n").unwrap();
        assert_eq!(host_label(Some(dir.path())).as_deref(), Some("laptop-3"));
        std::fs::write(dir.path().join("config.toml"), "host = [\n").unwrap();
        assert_eq!(host_label(Some(dir.path())).as_deref(), Some("laptop-2"));
    }

    #[test]
    fn a_pin_reads_back_from_the_hex_join_wrote() {
        let pin: [u8; 32] = std::array::from_fn(|i| (i * 7) as u8);
        assert_eq!(unhex(&crate::serve::hex(&pin)).unwrap(), pin);
        assert!(unhex("abc").is_err());
        assert!(unhex(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn a_url_names_an_https_host_and_port() {
        assert_eq!(
            authority_url("https://desktop.lan:7443/").unwrap(),
            "https://desktop.lan:7443"
        );
        assert!(authority_url("http://desktop.lan:7443").is_err());
        assert!(authority_url("https://desktop.lan").is_err());
        assert!(authority_url("https://desktop.lan:7443/v1").is_err());
        assert!(authority_url("https://::1:7443").is_err());
        assert_eq!(
            authority_url("https://[::1]:7443").unwrap(),
            "https://[::1]:7443"
        );
    }
}
