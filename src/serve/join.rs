//! `loopherd authority join`: pair this machine with a served authority, pin its certificate, and point `config.toml` at it (D277).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::json;

use super::client::{Pairing, RemoteLog};
use super::identity::hex;
use super::trust::{is_device_name, write_private};
use crate::ledger::AgentRecord;

pub struct Join<'a> {
    pub url: &'a str,
    pub device: &'a str,
    pub config_dir: &'a Path,
    /// What [`live_herds`] found in this machine's ledger.
    pub live_herds: &'a [String],
}

/// Pairs with the authority at `join.url`: shows its certificate's fingerprint, reads the code from `input`, then writes the token, pin and device name to `authority/client.json` and the URL to `config.toml`.
pub fn join(join: &Join, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    if !join.live_herds.is_empty() {
        bail!(
            "this machine has live embedded herds: {}; retire their members before joining an authority (D211)",
            join.live_herds.join(", ")
        );
    }
    let url = authority_url(join.url)?;
    let config = join.config_dir.join("config.toml");
    if let Some(crate::config::AuthoritySetting::Serves(_)) =
        crate::config::read(&config)?.authority
    {
        bail!(
            "this machine serves an authority ([authority] in {}), so it doesn't join one",
            config.display()
        );
    }
    if let Some(old) = crate::config::joined_authority(&config)?
        && old != url
    {
        writeln!(
            out,
            "this machine is joined to {old}; joining {url} replaces it"
        )?;
    }
    let pairing = Pairing::connect(address(&url)?)
        .with_context(|| format!("reach the authority at {url}"))?;
    let pin = hex(&pairing.fingerprint());
    writeln!(out, "{url} shows certificate sha256 {pin}")?;
    writeln!(
        out,
        "check it matches what `loopherd authority pair` printed there before typing the code"
    )?;
    write!(out, "pairing code: ")?;
    out.flush()?;
    let mut code = String::new();
    input
        .read_line(&mut code)
        .context("read the pairing code")?;
    let token = pairing
        .pair(code.trim(), join.device)
        .context("pair with the authority")?;
    let client = json!({ "url": url, "device": join.device, "token": token, "pin": pin });
    write_private(
        &join.config_dir.join("authority").join("client.json"),
        &serde_json::to_string_pretty(&client)?,
    )?;
    crate::config::set_joined_authority(&config, &url)?;
    writeln!(out, "joined {url} as {}", join.device)?;
    Ok(())
}

/// This machine's pairing with the authority it joined, as [`join`] kept it.
pub struct Joined {
    pub url: String,
    pub device: String,
    pub pin: [u8; 32],
    pub log: RemoteLog,
}

/// The authority `config_dir`'s `authority/client.json` pairs this machine with.
pub fn joined(config_dir: &Path) -> Result<Joined> {
    #[derive(serde::Deserialize)]
    struct Client {
        url: String,
        device: String,
        token: String,
        pin: String,
    }
    let path = config_dir.join("authority").join("client.json");
    let again = || {
        format!(
            "read {}; run `loopherd authority join` again",
            path.display()
        )
    };
    let text = std::fs::read_to_string(&path).with_context(again)?;
    let client: Client = serde_json::from_str(&text).with_context(again)?;
    let pin = unhex(&client.pin).with_context(again)?;
    let log = RemoteLog::new(address(&client.url)?, pin, client.token)?;
    Ok(Joined {
        url: client.url,
        device: client.device,
        pin,
        log,
    })
}

/// The URL in `config_dir`'s `authority/client.json`, if this machine holds a pairing.
pub fn paired_url(config_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_dir.join("authority").join("client.json")).ok()?;
    let client: serde_json::Value = serde_json::from_str(&text).ok()?;
    client["url"].as_str().map(str::to_string)
}

fn unhex(text: &str) -> Result<[u8; 32]> {
    let bytes: Option<Vec<u8>> = (0..text.len())
        .step_by(2)
        .map(|i| {
            text.get(i..i + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect();
    match bytes.map(<[u8; 32]>::try_from) {
        Some(Ok(pin)) => Ok(pin),
        _ => bail!("the pin {text:?} isn't 64 hex digits"),
    }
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
pub fn live_herds(ledger: &BTreeMap<String, AgentRecord>) -> Vec<String> {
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
    if host.is_empty() || host.contains('/') || port.parse::<u16>().is_err() {
        bail!(shape());
    }
    Ok(format!("https://{host_port}"))
}

fn address(url: &str) -> Result<SocketAddr> {
    let host_port = url.trim_start_matches("https://");
    host_port
        .to_socket_addrs()
        .with_context(|| format!("look up {host_port}"))?
        .next()
        .with_context(|| format!("{host_port} has no address"))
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
    }
}
