//! `loopherd authority join`: pair this machine with an authority, trusting its certificate through this machine's roots or pinning it to `--pin`, and point `config.toml` at it (D277, D370).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, ErrorKind, Write};
use std::net::{Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::client::{Address, Certificate, Pairing, RemoteLog};
use super::identity::hex;
use super::trust::{Trust, is_device_name, write_private};
use crate::herd_log::{HerdLog, LogError};
use crate::host_loop::outbox::Outbox;
use crate::joined::Place;
use crate::ledger::AgentRecord;

pub struct Join<'a> {
    pub url: &'a str,
    /// `--device`; without it this machine joins as the label it has, which leaves its members' alone.
    pub device: Option<&'a str>,
    pub config_dir: &'a Path,
    /// loopherd's state dir, which says which herds this machine follows.
    pub state: &'a Path,
    /// This machine's ledger.
    pub members: &'a BTreeMap<String, AgentRecord>,
    /// Reads it again, for what changed while the code was typed.
    pub members_now: &'a dyn Fn() -> Result<BTreeMap<String, AgentRecord>>,
    /// `--follow`: the only herds to follow there; none leaves `follow` as it is.
    pub follow: &'a [String],
    /// Print how to share this machine's herds too.
    pub host: bool,
    /// `--pin`: the SHA-256 the authority's certificate must have, as 64 hex digits; without it the certificate must chain to a trusted root.
    pub pin: Option<&'a str>,
}

/// Pairs with the authority at `join.url`: checks its certificate against `join.pin`, or without one through this machine's roots, before reading the code from `input`, then writes the token to its own file, the URL, any pin and the device name to `authority/client.json`, and the URL to `config.toml`.
pub fn join(join: &Join, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    join_reaching(join, &Address::of_url, input, out)
}

/// [`join`], reaching the authority at the address `reach` gives for its URL.
pub(super) fn join_reaching(
    join: &Join,
    reach: &dyn Fn(&str) -> Result<Address>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<()> {
    let config = join.config_dir.join("config.toml");
    let file = crate::config::read(&config)?;
    let hosted = crate::config::hosted_authority(&config)?;
    let earlier = match &hosted {
        Some(url) => Some(url.clone()),
        None => crate::config::joined_authority(&config)?,
    };
    let current = host_label(Some(join.config_dir));
    let device = match (join.device, &current) {
        (Some(device), _) => device.to_string(),
        (None, Some(current)) if is_device_name(current) => current.clone(),
        (None, Some(current)) => bail!(
            "this machine's label {current:?} is no device name, which has 1 to 64 letters, \
             digits, -, _ or .; change host in {}, or pass --device <name>",
            config.display()
        ),
        (None, None) => default_device_name()?,
    };
    let device = device.as_str();
    let current_label = current.clone();
    if let Some(current) = current.filter(|current| current != device) {
        let relabelled: Vec<&str> = (join.members.values())
            .filter(|r| !r.retired && r.host.as_deref() == Some(current.as_str()))
            .map(|r| r.name.as_str())
            .collect();
        if !relabelled.is_empty() {
            bail!(
                "joining as {device} would leave this machine's unretired members on {current} looking hosted elsewhere: {}; retire them, or join with --device {current}",
                relabelled.join(", ")
            );
        }
    }
    let url = authority_url(join.url)?;
    let paired = paired_url(join.config_dir);
    if let Some(old) = (earlier.as_ref().or(paired.as_ref())).filter(|old| **old != url) {
        refuse_followed_members(join, old, &url)?;
    }
    let pin = join
        .pin
        .map(|pin| unhex(pin).context("--pin takes the certificate's sha256"))
        .transpose()?;
    let kept = client(join.config_dir)
        .ok()
        .filter(|(client, _, _)| client.url == url)
        .map(|(_, certificate, _)| certificate);
    let roots_key = roots_key_kept(join, &config, &url);
    let key = pin.unwrap_or(roots_key);
    let place = Place::of(join.state, join.config_dir, Some(&key));
    if earlier.is_none() && paired.is_none() {
        refuse_left_members(join, &place, &url)?;
    }
    let follow: BTreeSet<String> = join.follow.iter().cloned().collect();
    let outbox = Outbox::following(place.clone(), join.state);
    let mut left_out = vec![];
    if !follow.is_empty() {
        for herd in &follow {
            crate::follow::refuse_own(&place, herd)?;
        }
        if hosted.as_ref() == Some(&url) {
            bail!(
                "{} still has the old `[authority] url` form, which follows no herd; start \
                 `loopherd host` to convert it, then run `loopherd authority follow <herd>`",
                config.display()
            );
        }
        left_out = place.herds_followed()?;
        left_out.retain(|herd| !follow.contains(herd));
        for herd in &left_out {
            crate::follow::refuse_in_use(&outbox, join.members, herd)?;
        }
    }
    if let Some(crate::config::AuthoritySetting::Serves(_)) = file.authority {
        bail!(
            "this machine serves an authority ([authority] in {}), so it doesn't join one",
            config.display()
        );
    }
    if let Some(old) = &earlier
        && *old != url
    {
        writeln!(
            out,
            "this machine is joined to {old}; joining {url} replaces it"
        )?;
    }
    let pairing = Pairing::connect(reach(&url)?, pin)
        .map_err(|e| saying_443_was_assumed(e, join.url, &url))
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
    // Held until `follow` is written, and checked before the code is spent.
    let mut held = vec![];
    for herd in &left_out {
        held.push(place.hold_off_starts(herd)?);
    }
    let mut unanswered = vec![];
    if !left_out.is_empty() {
        let members = (join.members_now)()?;
        for herd in &left_out {
            unanswered.push(crate::follow::refuse_in_use(&outbox, &members, herd)?);
        }
    }
    let token = pairing
        .pair(code.trim(), device)
        .context("pair with the authority")?;
    let trusted = pin.map_or(Certificate::Public, Certificate::Pinned);
    let log = RemoteLog::new(reach(&url)?, trusted, token.clone())?;
    let rejoined = earlier.as_ref() == Some(&url);
    match log.herds() {
        // The herds an earlier `--host` publishes here are listed under their own names.
        Ok(_) if hosted.is_some() && rejoined => {}
        Ok(listed) => refuse_clashes(join, &url, device, &listed, rejoined)?,
        // Of two herds with one name, the one this machine had first is used, and doctor names it.
        Err(e) => writeln!(
            out,
            "warning: {url}'s herds weren't checked for names this machine's own have: {e}"
        )?,
    }
    // Joined to it still, a copy says a followed herd came before the herd file here.
    if !rejoined || paired.as_ref() != Some(&url) {
        place.forget_defined()?;
    }
    // Asked through the pairing about to be replaced, as no list here names them.
    let stopped = match &hosted {
        Some(old) if !rejoined => Some((
            old,
            NoLongerPublished::ask(join, current_label.unwrap_or_default())?,
        )),
        _ => None,
    };
    let other_key = (roots_key != digest_of(&url)).then(|| hex(&roots_key));
    let kept = KeptToken {
        url: url.clone(),
        device: device.to_string(),
        token,
        key: other_key.clone(),
    };
    let mut client = json!({ "url": url, "device": device });
    if let Some(pin) = pin {
        client["pin"] = json!(hex(&pin));
    }
    if let Some(key) = other_key {
        client["key"] = json!(key);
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
    if !follow.is_empty() {
        // First, so that it never follows the rest meanwhile.
        crate::config::set_follow(&config, &follow)?;
    }
    drop(held);
    for (herd, unanswered) in left_out.iter().zip(unanswered) {
        crate::follow::say_unanswered(herd, unanswered, out)?;
    }
    let unshared = crate::config::set_joined_authority(&config, &url)?;
    crate::config::set_host(&config, device)?;
    writeln!(out, "joined {url} as {device}")?;
    if let Some((old, stopped)) = stopped {
        stopped.say(old, out)?;
    }
    if !unshared.is_empty() {
        writeln!(
            out,
            "emptied [shared] in {}: {} went up to the authority joined before, which keeps \
             its copy, and {} private here until shared again",
            config.display(),
            unshared.join(", "),
            if unshared.len() == 1 { "is" } else { "are" }
        )?;
    }
    if join.host {
        writeln!(out, "{HOW_TO_SHARE}")?;
    }
    Ok(())
}

/// The key this machine files what it keeps of the authority at `url` under
/// while it trusts it through the roots: the one its pairing names, pinned now
/// or not, else the one of the spelling in `config` or the one typed, where
/// something is filed under that, else the one of `url` itself (D513).
fn roots_key_kept(join: &Join, config: &Path, url: &str) -> [u8; 32] {
    let paired = client(join.config_dir).ok();
    let paired = paired.map(|(client, _, _)| (client.url, client.roots_key));
    let held = || {
        let text = std::fs::read_to_string(token_file(join.config_dir)).ok()?;
        let held: KeptToken = serde_json::from_str(&text).ok()?;
        let key = roots_key(&held.url, held.key.as_deref()).ok()?;
        Some((one_form(&held.url), key))
    };
    let of_url = |(kept, key): (String, [u8; 32])| (kept == url).then_some(key);
    if let Some(key) = paired.and_then(of_url).or_else(|| held().and_then(of_url)) {
        return key;
    }
    let configured = crate::config::authority_as_written(config);
    let spellings = [configured.as_deref(), Some(join.url)];
    (spellings.into_iter().flatten())
        .filter(|written| one_form(written) == url)
        .map(key_as_written)
        .find(|key| crate::joined::files_under(join.state, key))
        .unwrap_or_else(|| digest_of(url))
}

/// `error`, met connecting to `url`, saying that its port was assumed when the
/// person `given` it as names none and nothing there answered as an authority.
fn saying_443_was_assumed(error: anyhow::Error, given: &str, url: &str) -> anyhow::Error {
    let assumed = matches!(host_and_port(given), Some((_, None)));
    let unconnected = error.is::<LogError>() || error.is::<std::io::Error>();
    if !(assumed && unconnected) {
        return error;
    }
    let host = url.trim_end_matches("443");
    anyhow!(
        "{error:#}; no port was given, so 443 was tried; if the authority listens on another, \
         name it: {host}<port>"
    )
}

/// What `join --host` prints of publishing a herd.
const HOW_TO_SHARE: &str = "this machine's herds are private; to share one, keep `loopherd host` \
                            running and run `loopherd herd share <herd>`";

/// Fails while this machine runs members of the herds it follows at `url`,
/// since joining `new` would leave no loop sending their writes (D399, D508).
/// Its own herds' members aren't `url`'s, so they go on.
fn refuse_followed_members(join: &Join, url: &str, new: &str) -> Result<()> {
    let key = pairing_key(join.config_dir).ok();
    let place = Place::of(join.state, join.config_dir, key.as_ref());
    let followed = (join.members.values()).filter(|r| !r.retired && !place.is_own_member(r));
    let names: Vec<&str> = followed.map(|record| record.name.as_str()).collect();
    if !names.is_empty() {
        bail!(
            "this machine runs members of {url}'s herds: {}; retire them before joining {new}",
            names.join(", ")
        );
    }
    Ok(())
}

/// Fails while this machine, whose pairing was removed by hand, still runs
/// members of herds it followed on another authority than `url`'s, `place`:
/// a herd of `url`'s of the same name would take them for its own (D508).
fn refuse_left_members(join: &Join, place: &Place, url: &str) -> Result<()> {
    let left = |r: &&AgentRecord| {
        let herd = r.herd.as_deref();
        !r.retired && herd.is_some_and(|herd| place.left_behind(herd))
    };
    let names: Vec<&str> = (join.members.values().filter(left))
        .map(|record| record.name.as_str())
        .collect();
    if !names.is_empty() {
        bail!(
            "this machine runs members of herds it followed on an authority it has left: {}; \
             retire them before joining {url}",
            names.join(", ")
        );
    }
    Ok(())
}

/// Fails when `url`, which lists `listed`, has a herd this machine would
/// follow that a herd file here names too (D508 item 7). Nothing is kept of
/// the pairing, which `device` holds on the authority until it's revoked.
/// A herd shared here is this machine's own on `url` only once `rejoined`.
fn refuse_clashes(
    join: &Join,
    url: &str,
    device: &str,
    listed: &[String],
    rejoined: bool,
) -> Result<()> {
    let place = Place::of(join.state, join.config_dir, None);
    let place = match rejoined {
        true => place,
        false => place.sharing_nothing(),
    };
    let place = match join.follow {
        [] => place,
        only => place.following_only(only.iter().cloned().collect()),
    };
    let clashes = place.clashes(listed);
    let Some(first) = clashes.first() else {
        return Ok(());
    };
    let named: Vec<String> = clashes
        .iter()
        .map(|herd| {
            let file = place.defined_in(herd);
            format!(
                "{url} has a herd {herd}, and so does this machine, in {}",
                file.display()
            )
        })
        .collect();
    bail!(
        "{}; nothing here was changed. Rename this machine's (`loopherd herd rename {first} <name>`), \
         or name the herds to follow with `--follow <herd>`; then run `loopherd authority revoke {device}` \
         where the authority runs, as the code is spent, and pair again",
        named.join("; ")
    )
}

/// The fix for a joined machine whose pairing doesn't work: `pair` prints the join with its `--pin` (D370).
pub const PAIR_AGAIN: &str = "pair again with the `loopherd authority join` command \
                              the host's `loopherd authority pair` prints";

/// This machine's pairing with the authority it joined, as [`join`] kept it.
#[derive(Clone)]
pub struct Joined {
    pub url: String,
    pub device: String,
    /// Tells this authority apart from others joined before: its pin, or the SHA-256 of its URL when it has none.
    pub key: [u8; 32],
    pub log: RemoteLog,
}

impl Joined {
    /// Whether this is `other`, not one made by pairing anew, even as the same device.
    pub fn is(&self, other: &Joined) -> bool {
        self.device == other.device && self.log.is_paired_as(&other.log)
    }
}

/// What `client.json` keeps, which every member may read; `local.json` holds its token too.
#[derive(serde::Deserialize)]
pub(super) struct Client {
    pub url: String,
    device: String,
    /// In a `client.json`, from a `join` before the token had a file of its own (D452).
    token: Option<String>,
    pin: Option<String>,
    /// The authority's key while it has no pin, as 64 hex digits, where it was first
    /// kept in another spelling than `url`, whose SHA-256 the key is (D513).
    key: Option<String>,
    /// That key, or else the SHA-256 of the URL as written.
    #[serde(skip)]
    roots_key: [u8; 32],
}

/// The token's own file, naming the pairing it belongs to.
#[derive(serde::Serialize, serde::Deserialize)]
struct KeptToken {
    url: String,
    device: String,
    token: String,
    /// As [`Client::key`], for when `client.json` is lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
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
    if (&one_form(&kept.url), &kept.device) != (&client.url, &client.device) {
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
    let mut client: Client = serde_json::from_str(&text).with_context(again)?;
    client.roots_key = roots_key(&client.url, client.key.as_deref()).with_context(again)?;
    let (certificate, key) = match &client.pin {
        Some(pin) => {
            let pin = unhex(pin).context("its pin").with_context(again)?;
            (Certificate::Pinned(pin), pin)
        }
        None => (Certificate::Public, client.roots_key),
    };
    client.url = one_form(&client.url);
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
    client["url"].as_str().map(one_form)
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
        bail!("{text:?} isn't 64 hex digits");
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

/// `url` as `https://<host>:<port>`, the one form an authority's address is
/// kept and compared in: 443 when it names no port, no path, and its host in
/// lower case without a trailing dot (D513).
pub fn authority_url(url: &str) -> Result<String> {
    let form = host_and_port(url).and_then(|(host, port)| {
        let host = one_host(host)?;
        (port != Some(0)).then(|| format!("https://{host}:{}", port.unwrap_or(443)))
    });
    form.with_context(|| {
        format!(
            "name the authority as https://<host> or https://<host>:<port>, got {url:?}; \
             the port may be left out and is then 443"
        )
    })
}

/// The host in `url` as written, an IPv6 address in its brackets, and the port
/// it names; `None` when `url` has another shape.
fn host_and_port(url: &str) -> Option<(&str, Option<u16>)> {
    let host_port = url.strip_prefix("https://")?.trim_end_matches('/');
    // The colons of an IPv6 address are inside its brackets.
    let host_end = host_port.rfind(']').map_or(0, |bracket| bracket + 1);
    let Some((rest, port)) = host_port[host_end..].split_once(':') else {
        return Some((host_port, None));
    };
    let digits = port.bytes().all(|b| b.is_ascii_digit());
    let port = port.parse().ok().filter(|_| digits)?;
    Some((&host_port[..host_end + rest.len()], Some(port)))
}

/// The one spelling of `host`; `None` when it is no host.
fn one_host(host: &str) -> Option<String> {
    if let Some(ipv6) = host.strip_prefix('[') {
        let ipv6 = ipv6.strip_suffix(']')?;
        // An interface's name has a case.
        let (address, zone) = ipv6.split_at(ipv6.find('%').unwrap_or(ipv6.len()));
        let address: Ipv6Addr = address.parse().ok()?;
        return Some(format!("[{address}{zone}]"));
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    let is_name = !name.is_empty()
        && !name.ends_with('.')
        && !name.contains(|c: char| c.is_whitespace() || "/?#@[]".contains(c));
    is_name.then(|| name.to_ascii_lowercase())
}

/// `url`, read from a file, as [`authority_url`] gives it, so that one written
/// in another spelling is the same authority; one that is no such address as it is.
pub fn one_form(url: &str) -> String {
    authority_url(url).unwrap_or_else(|_| url.to_string())
}

/// The key of an authority trusted through the roots that `client.json` names
/// as `url`: its SHA-256 with the host as written, as an earlier loopherd
/// filed what it kept of the authority under that.
fn key_as_written(url: &str) -> [u8; 32] {
    let written =
        host_and_port(url).map(|(host, port)| format!("https://{host}:{}", port.unwrap_or(443)));
    digest_of(written.as_deref().unwrap_or(url))
}

/// The key a pairing file that names its authority as `url`, and maybe its
/// `key`, gives it while it has no pin.
fn roots_key(url: &str, key: Option<&str>) -> Result<[u8; 32]> {
    match key {
        Some(key) => unhex(key).context("its key"),
        None => Ok(key_as_written(url)),
    }
}

fn digest_of(url: &str) -> [u8; 32] {
    Sha256::digest(url).into()
}

/// [`one_form`] of a URL kept in a file.
pub fn kept_url<'de, D: serde::Deserializer<'de>>(from: D) -> Result<String, D::Error> {
    <String as serde::Deserialize>::deserialize(from).map(|url| one_form(&url))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_url_names_an_https_host_and_a_port_that_is_443_when_left_out() {
        for (given, url) in [
            ("https://desktop.lan:7443/", "https://desktop.lan:7443"),
            ("https://[::1]:7443", "https://[::1]:7443"),
            ("https://[fe80::1%2]:7443", "https://[fe80::1%2]:7443"),
            ("https://cloud.example", "https://cloud.example:443"),
            ("https://cloud.example/", "https://cloud.example:443"),
            ("https://cloud.example:443", "https://cloud.example:443"),
            ("https://192.0.2.7", "https://192.0.2.7:443"),
            ("https://192.0.2.7/", "https://192.0.2.7:443"),
            ("https://[2001:db8::1]", "https://[2001:db8::1]:443"),
            ("https://[2001:db8::1]/", "https://[2001:db8::1]:443"),
            ("https://Cloud.Example", "https://cloud.example:443"),
            ("https://CLOUD.example:7443/", "https://cloud.example:7443"),
            ("https://cloud.example.", "https://cloud.example:443"),
            ("https://Cloud.Example.:443", "https://cloud.example:443"),
            ("https://[2001:DB8::A]", "https://[2001:db8::a]:443"),
            ("https://[2001:db8:0:0::a]", "https://[2001:db8::a]:443"),
            // An interface's name has a case.
            ("https://[FE80::1%Eth0]:7443", "https://[fe80::1%Eth0]:7443"),
        ] {
            assert_eq!(authority_url(given).unwrap(), url, "{given}");
        }
    }

    #[test]
    fn a_url_with_a_path_no_host_a_bare_ipv6_address_or_a_bad_port_is_refused() {
        for given in [
            "http://cloud.example",
            "http://desktop.lan:7443",
            "cloud.example",
            "https://desktop.lan:7443/v1",
            "https://cloud.example/v1",
            "https://cloud.example?a=b",
            "https://cloud.example#a",
            "https://me@cloud.example",
            "https://",
            "https:///",
            "https://:443",
            "https://[]",
            "https://[]:443",
            "https://[::1",
            "https://[::1]x",
            "https://[cloud.example]",
            "https://::1",
            "https://::1:7443",
            "https://2001:db8::1",
            "https://cloud.example:",
            "https://cloud.example:port",
            "https://cloud.example:+443",
            "https://cloud.example:65536",
            "https://cloud.example:0",
            "https://127.0.0.1:0",
            "https://[::1]:00",
            "https://.",
            "https://.:443",
            "https://cloud.example..",
            "https://[::1]:",
        ] {
            let refusal = authority_url(given).unwrap_err().to_string();
            assert!(
                refusal.contains("the port may be left out and is then 443"),
                "{given}: {refusal}"
            );
        }
    }

    #[test]
    fn a_pairing_kept_with_no_port_is_the_one_kept_with_443() {
        let pairings = ["https://127.0.0.1:443", "https://127.0.0.1"].map(|url| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(token_dir(dir.path())).unwrap();
            let client = json!({"url": url, "device": "laptop"}).to_string();
            std::fs::write(dir.path().join("authority/client.json"), client).unwrap();
            // The token's own file names the other form.
            let token = json!({"url": "https://127.0.0.1", "device": "laptop", "token": "t"});
            std::fs::write(token_file(dir.path()), token.to_string()).unwrap();
            assert_eq!(
                paired_url(dir.path()).as_deref(),
                Some("https://127.0.0.1:443")
            );
            joined(dir.path()).unwrap()
        });
        for pairing in &pairings {
            assert_eq!(pairing.url, "https://127.0.0.1:443");
            // Names what this machine has kept of the authority since before a port could be left out.
            assert_eq!(
                pairing.key,
                <[u8; 32]>::from(Sha256::digest("https://127.0.0.1:443"))
            );
        }
        assert!(pairings[0].is(&pairings[1]));
    }

    /// Every state of the files a join reads its key from, on a machine whose
    /// state is filed under the host's old spelling.
    #[test]
    fn a_join_finds_the_key_state_is_filed_under_whichever_file_still_tells_it() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum File {
            Missing,
            Unreadable,
            Garbled,
            Old,
            New,
            OldPinned,
            NewPinned,
        }
        use File::*;
        let (old, new) = ("https://Cloud.Example:443", "https://cloud.example:443");
        let key = digest_of(old);
        let pairing = |file: File| {
            let mut kept = json!({"device": "laptop", "token": "t"});
            kept["url"] = json!(if matches!(file, Old | OldPinned) {
                old
            } else {
                new
            });
            if matches!(file, New | NewPinned) {
                kept["key"] = json!(hex(&key));
            }
            if matches!(file, OldPinned | NewPinned) {
                kept["pin"] = json!("ab".repeat(32));
            }
            kept.to_string()
        };
        let put = |path: &Path, file: File, text: String| match file {
            Missing => {}
            Unreadable => std::fs::create_dir_all(path).unwrap(),
            Garbled => std::fs::write(path, "{").unwrap(),
            _ => std::fs::write(path, text).unwrap(),
        };
        let clients = [Missing, Unreadable, Garbled, Old, New, OldPinned, NewPinned];
        for client in clients {
            for token in [Missing, Unreadable, Garbled, Old, New] {
                for config in [Missing, Old, New] {
                    for typed in [old, new] {
                        let dir = tempfile::tempdir().unwrap();
                        let state = dir.path();
                        std::fs::create_dir_all(token_dir(state)).unwrap();
                        let folder = Place::new(state, &key).cursors;
                        std::fs::create_dir_all(folder).unwrap();
                        put(
                            &state.join("authority/client.json"),
                            client,
                            pairing(client),
                        );
                        put(&token_file(state), token, pairing(token));
                        let url = if config == Old { old } else { new };
                        let toml = state.join("config.toml");
                        put(&toml, config, format!("authority = \"{url}\"\n"));
                        let join = Join {
                            url: typed,
                            device: None,
                            config_dir: state,
                            state,
                            members: &BTreeMap::new(),
                            members_now: &|| Ok(BTreeMap::new()),
                            follow: &[],
                            host: false,
                            pin: None,
                        };

                        let found = roots_key_kept(&join, &toml, new);

                        // With the old spelling in no file and not typed, nothing tells it.
                        let lost = |file| matches!(file, Missing | Unreadable | Garbled);
                        let untold = lost(client) && lost(token) && config != Old && typed == new;
                        let filed = if untold { digest_of(new) } else { key };
                        assert_eq!(found, filed, "{client:?} {token:?} {config:?} {typed}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_join_in_a_spelling_nothing_is_filed_under_takes_the_one_spellings_key() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("config.toml");
        std::fs::write(&toml, "authority = \"https://Cloud.Example\"\n").unwrap();
        let join = Join {
            url: "https://CLOUD.example",
            device: None,
            config_dir: dir.path(),
            state: dir.path(),
            members: &BTreeMap::new(),
            members_now: &|| Ok(BTreeMap::new()),
            follow: &[],
            host: false,
            pin: None,
        };
        let url = "https://cloud.example:443";
        assert_eq!(roots_key_kept(&join, &toml, url), digest_of(url));
    }

    #[test]
    fn a_pairing_kept_in_another_spelling_is_the_same_with_the_key_it_had() {
        for (kept, keyed_by) in [
            ("https://Cloud.Example:443", "https://Cloud.Example:443"),
            ("https://Cloud.Example", "https://Cloud.Example:443"),
            ("https://cloud.example.:443", "https://cloud.example.:443"),
            ("https://cloud.example:443", "https://cloud.example:443"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(token_dir(dir.path())).unwrap();
            let pairing = json!({"url": kept, "device": "laptop"}).to_string();
            std::fs::write(dir.path().join("authority/client.json"), pairing).unwrap();
            let held = json!({"url": kept, "device": "laptop", "token": "t"}).to_string();
            std::fs::write(token_file(dir.path()), held).unwrap();

            let url = "https://cloud.example:443";
            assert_eq!(paired_url(dir.path()).as_deref(), Some(url), "{kept}");
            let (client, _, key) = client(dir.path()).unwrap();
            assert_eq!(client.url, url, "{kept}");
            assert_eq!(token(dir.path(), &client).unwrap(), "t", "{kept}");
            assert_eq!(key, <[u8; 32]>::from(Sha256::digest(keyed_by)), "{kept}");
        }
    }
}

/// The herds here that a machine on the old `[authority] url` form published
/// there until it joined another authority.
#[derive(Default)]
struct NoLongerPublished {
    herds: Vec<String>,
    /// Those the authority didn't answer for.
    untold: Vec<String>,
}

impl NoLongerPublished {
    fn ask(join: &Join, label: String) -> Result<NoLongerPublished> {
        use crate::authority::Herds;
        let (config, state) = (join.config_dir.to_path_buf(), join.state.to_path_buf());
        let own = crate::addressed::OwnHerds::new(config, state, label);
        let mut told = NoLongerPublished::default();
        for herd in crate::herd::FileHerds::new(join.config_dir).names()? {
            match own.shares(&herd) {
                Ok(true) => told.herds.push(herd),
                Ok(false) => {}
                Err(_) => told.untold.push(herd),
            }
        }
        Ok(told)
    }

    fn say(&self, old: &str, out: &mut dyn Write) -> Result<()> {
        if !self.herds.is_empty() {
            writeln!(
                out,
                "this machine no longer publishes {} to {old}, which keeps its copy; \
                 `loopherd herd share <herd>` shares a herd on the authority joined now",
                self.herds.join(", ")
            )?;
        }
        if !self.untold.is_empty() {
            writeln!(
                out,
                "couldn't ask whether it published {} to {old}; it publishes none of its herds \
                 there any more, and `loopherd herd share <herd>` shares one on the authority \
                 joined now",
                self.untold.join(", ")
            )?;
        }
        Ok(())
    }
}
