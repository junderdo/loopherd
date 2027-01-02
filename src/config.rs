//! `$LOOPHERD_CONFIG_DIR/config.toml`: user-wide settings, every one optional.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use toml_edit::{DocumentMut, Item, RawString, Table, TableLike, Value};

use crate::context::{self, Limit, check_limit, check_tokens};
use crate::herd::{self, SwitchValues};
use crate::line_ending;
use crate::replace;
use crate::serve::one_form;
use crate::tui::theme::Palette;
use crate::view_pane::Layout;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    pub default_context_limit: Option<Limit>,
    pub context_window: Option<u64>,
    /// A model id's window, over `context_window` and the built-in table.
    #[serde(default)]
    pub context_windows: BTreeMap<String, u64>,
    pub shepherd: Option<ShepherdConfig>,
    /// Each lead's switches where its herd file's `[lead]` leaves one unset.
    pub lead_defaults: Option<SwitchValues>,
    pub herdr_plugin: Option<HerdrPluginConfig>,
    pub view: Option<ViewConfig>,
    pub doctor: Option<DoctorConfig>,
    pub authority: Option<AuthoritySetting>,
    /// This machine's host label, which its members' ledger records carry;
    /// unset, its hostname.
    pub host: Option<String>,
    /// The herds this machine follows on the authority it joined; unset, every one (D508).
    pub follow: Option<BTreeSet<String>>,
    /// The herds defined here that this machine publishes to the authority it
    /// joined; one defined here and not listed is private (D508).
    #[serde(default)]
    pub shared: BTreeMap<String, Share>,
    /// The authority `shared` was written for, a URL or [`OWN_SERVE`]; unset,
    /// the one joined. Read for any other authority, `shared` is empty (D527).
    shared_on: Option<String>,
    /// The shepherd here over a herd this machine follows, by herd, over its
    /// herd file's `shepherd`; `shepherd` is the default one (D508).
    #[serde(default)]
    pub shepherds: BTreeMap<String, String>,
    /// A herd's repo on this machine, by herd, where it isn't the herd's `repo`.
    #[serde(default)]
    pub repos: BTreeMap<String, String>,
    /// The `gh` login a herd's members use on this machine, by herd.
    #[serde(default)]
    pub gh_accounts: BTreeMap<String, String>,
    /// A herd's queue `max` on this machine, by herd, over its herd file's.
    #[serde(default)]
    pub max: BTreeMap<String, u32>,
    /// Read and checked by `notify`, so a broken table can't cost the rest.
    #[serde(rename = "notify")]
    _notify: Option<toml::Value>,
}

/// `shared_on` for the authority this machine's own `serve` is.
const OWN_SERVE: &str = "serve";

impl ConfigFile {
    /// The authority this machine shares its herds on, as `shared_on` names it.
    fn shares_on(&self) -> &str {
        match &self.authority {
            Some(AuthoritySetting::Joined(url) | AuthoritySetting::Hosts(url)) => url,
            _ => OWN_SERVE,
        }
    }

    /// Whether this machine joined another machine's authority.
    pub fn joined(&self) -> bool {
        matches!(self.authority, Some(AuthoritySetting::Joined(_)))
    }
}

/// How much of a shared herd goes up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "toml::Value")]
pub enum Share {
    /// All but what had ended before the herd was shared, then.
    Since(SystemTime),
    /// All its history, as for a herd published before herds were shared one by one.
    Whole,
}

impl TryFrom<toml::Value> for Share {
    type Error = String;

    fn try_from(value: toml::Value) -> Result<Self, String> {
        let since = match &value {
            toml::Value::Boolean(true) => return Ok(Share::Whole),
            toml::Value::String(text) => text.parse().ok().and_then(instant),
            toml::Value::Datetime(at) => instant(*at),
            _ => None,
        };
        since
            .map(Share::Since)
            .ok_or_else(|| format!("a shared herd is set to an RFC 3339 time or true, got {value}"))
    }
}

impl serde::Serialize for Share {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        match self {
            Share::Since(at) => humantime::format_rfc3339_seconds(*at)
                .to_string()
                .serialize(to),
            Share::Whole => true.serialize(to),
        }
    }
}

impl From<Share> for Value {
    fn from(share: Share) -> Value {
        match share {
            Share::Since(at) => humantime::format_rfc3339_seconds(at).to_string().into(),
            Share::Whole => true.into(),
        }
    }
}

/// `None` for a date or time alone, or one with no offset from UTC.
fn instant(at: toml::value::Datetime) -> Option<SystemTime> {
    let ahead = match (at.date?, at.time?, at.offset?) {
        (_, _, toml::value::Offset::Z) => 0,
        (_, _, toml::value::Offset::Custom { minutes }) => i64::from(minutes) * 60,
    };
    let utc = toml::value::Datetime {
        offset: Some(toml::value::Offset::Z),
        ..at
    };
    let local = humantime::parse_rfc3339(&utc.to_string()).ok()?;
    let by = Duration::from_secs(ahead.unsigned_abs());
    match ahead < 0 {
        true => local.checked_add(by),
        false => local.checked_sub(by),
    }
}

/// `authority`: `"embedded"`, the `https://` URL of an authority this
/// machine joined, or an `[authority]` table: one that `listen`s serves an
/// authority, and one naming a `url` hosts its herds on that remote authority.
/// A URL is read in the one form an authority's address has (D513).
#[derive(Debug, Deserialize)]
#[serde(try_from = "toml::Value")]
pub enum AuthoritySetting {
    Embedded,
    Joined(String),
    Serves(AuthorityConfig),
    Hosts(String),
}

impl TryFrom<toml::Value> for AuthoritySetting {
    type Error = String;

    fn try_from(value: toml::Value) -> Result<Self, String> {
        match value {
            toml::Value::String(s) if s == "embedded" => Ok(AuthoritySetting::Embedded),
            toml::Value::String(s) if s.starts_with("https://") => {
                Ok(AuthoritySetting::Joined(one_form(&s)))
            }
            table @ toml::Value::Table(_) => {
                let table: AuthorityConfig = table
                    .try_into()
                    .map_err(|e: toml::de::Error| e.message().to_string())?;
                match table.url {
                    None => Ok(AuthoritySetting::Serves(table)),
                    Some(_) if !table.listen.is_empty() => Err(
                        "[authority] either listens, serving one, or names the url of a remote one, not both"
                            .into(),
                    ),
                    Some(url) if url.starts_with("https://") => {
                        Ok(AuthoritySetting::Hosts(one_form(&url)))
                    }
                    Some(url) => Err(format!("[authority] url must be an https:// URL, got {url:?}")),
                }
            }
            other => Err(format!(
                "authority must be \"embedded\", an https:// URL or an [authority] table, got {other}"
            )),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityConfig {
    #[serde(default)]
    pub listen: Vec<SocketAddr>,
    url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShepherdConfig {
    pub context_limit: Option<Limit>,
    /// The shepherd restarts itself after its handoff; on unless set false.
    pub self_restart: Option<bool>,
    /// Minutes the self-restart waits for no prompt in the shepherd's pane.
    pub self_restart_quiet: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HerdrPluginConfig {
    pub revive_on_startup: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoctorConfig {
    /// Doctor asks GitHub for the latest release; on unless set false.
    pub release_check: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewConfig {
    /// Checked by `view_theme`, so a theme it doesn't know can't cost the rest.
    pub theme: Option<String>,
    /// Checked by `view_layout`, so a layout it doesn't know can't cost the rest.
    pub layout: Option<String>,
}

/// `config` parsed and checked; a missing file is an empty one.
pub fn read(config: &Path) -> Result<ConfigFile> {
    check(&read_text(config)?)
        .map_err(|e| match crate::private_names::is_answering() {
            // Its error quotes the line at fault, which may name any herd, and
            // nothing tells that from the error's own words.
            true => anyhow::anyhow!("it can't be used; `loopherd doctor` on that machine says why"),
            false => e,
        })
        .with_context(|| config.display().to_string())
}

/// Whether `config_dir`'s `config.toml` joins an authority or hosts its
/// herds on a remote one, so this machine reaches it through a pairing. One
/// that can't be read leaves a machine holding a pairing paired, unless
/// `serve` has run there.
pub fn paired(config_dir: &Path) -> bool {
    match read(&config_dir.join("config.toml")) {
        Ok(file) => matches!(
            file.authority,
            Some(AuthoritySetting::Joined(_) | AuthoritySetting::Hosts(_))
        ),
        Err(_) => {
            crate::serve::paired_url(config_dir).is_some() && !crate::serve::has_served(config_dir)
        }
    }
}

/// The addresses `[authority] listen` names, none when `config` has no such table.
pub fn authority_listen(config: &Path) -> Result<Vec<SocketAddr>> {
    match read(config)?.authority {
        Some(AuthoritySetting::Serves(serves)) => Ok(serves.listen),
        _ => Ok(vec![]),
    }
}

/// The URL of the authority this machine joined, `None` when it is embedded or serves.
pub fn joined_authority(config: &Path) -> Result<Option<String>> {
    match read(config)?.authority {
        Some(AuthoritySetting::Joined(url)) => Ok(Some(url)),
        _ => Ok(None),
    }
}

/// The URL of the remote authority this machine hosts its herds on, from `[authority] url`.
pub fn hosted_authority(config: &Path) -> Result<Option<String>> {
    match read(config)?.authority {
        Some(AuthoritySetting::Hosts(url)) => Ok(Some(url)),
        _ => Ok(None),
    }
}

/// The URL of the remote authority this machine publishes herds to: the one an
/// `[authority]` table hosts them on, or the one it joined once it shares any.
pub fn publishing_authority(config: &Path) -> Result<Option<String>> {
    let file = read(config)?;
    Ok(match file.authority {
        Some(AuthoritySetting::Hosts(url)) => Some(url),
        Some(AuthoritySetting::Joined(url)) if !file.shared.is_empty() => Some(url),
        _ => None,
    })
}

/// Writes `[authority] url = "<url>"` as `join --host` did before D508, replacing an earlier join or host; refuses on a machine that serves.
#[cfg(test)]
pub fn set_hosted_authority(config: &Path, url: &str) -> Result<()> {
    edit(config, |doc| {
        if doc
            .get("authority")
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.contains_key("listen"))
        {
            bail!(
                "this machine serves an authority ([authority] in {}), so it doesn't host on one",
                config.display()
            );
        }
        doc.remove("authority");
        let mut table = Table::new();
        table.insert("url", toml_edit::value(url));
        doc.insert("authority", Item::Table(table));
        Ok(())
    })
}

/// Writes `authority = "<url>"`, and returns the herds `[shared]` listed when
/// that was for another URL, which empties it. An `[authority]` table hosting
/// on the same `url` stays, for `loopherd host` to convert; refuses on a
/// machine that serves.
pub fn set_joined_authority(config: &Path, url: &str) -> Result<Vec<String>> {
    let mut unshared = vec![];
    let same = |other: &str| one_form(other) == one_form(url);
    edit(config, |doc| {
        let authority = doc.get("authority");
        let hosted_on = hosted_url(doc);
        if hosted_on.is_some_and(same) {
            return Ok(());
        }
        if hosted_on.is_none() && authority.is_some_and(Item::is_table_like) {
            bail!(
                "this machine serves an authority ([authority] in {}), so it doesn't join one",
                config.display()
            );
        }
        if !authority.and_then(Item::as_str).is_some_and(same)
            && let Some(shared) = doc.remove("shared")
        {
            let herds = shared.as_table_like().into_iter().flat_map(|t| t.iter());
            unshared = herds.map(|(herd, _)| herd.to_string()).collect();
        }
        join_in(doc, url);
        fit_shared(doc);
        Ok(())
    })?;
    Ok(unshared)
}

/// Rewrites an `[authority]` table hosting on `url` to the form that shares
/// herd by herd, listing `published` as shared whole and following none (D508
/// item 14). Refuses, changing nothing, a config that no longer hosts on `url`.
pub fn convert_hosted_authority(config: &Path, url: &str, published: &[String]) -> Result<()> {
    edit(config, |doc| {
        if hosted_url(doc).map(one_form) != Some(one_form(url)) {
            bail!("{} no longer hosts on {url}", config.display());
        }
        join_in(doc, url);
        replace_value(
            doc.as_table_mut(),
            "follow",
            Value::Array(toml_edit::Array::new()),
        );
        for herd in published {
            share_in(doc, herd, Share::Whole)?;
        }
        Ok(())
    })
}

/// The URL of the remote authority `config` names, spelled as it is there.
pub fn authority_as_written(config: &Path) -> Option<String> {
    let doc: DocumentMut = read_text(config).ok()?.parse().ok()?;
    let joined = doc.get("authority").and_then(Item::as_str);
    joined.or_else(|| hosted_url(&doc)).map(str::to_string)
}

/// The `url` of `doc`'s `[authority]` table.
fn hosted_url(doc: &DocumentMut) -> Option<&str> {
    doc.get("authority")?.as_table_like()?.get("url")?.as_str()
}

/// Sets `authority` to `url`, in place of a table hosting on one, whose
/// comments it keeps, and has a `shared_on` naming that authority spell it the
/// same, as an earlier loopherd compares the two as text (D513).
fn join_in(doc: &mut DocumentMut, url: &str) {
    let table = match doc.get("authority").is_some_and(Item::is_table) {
        true => doc.remove("authority"),
        false => None,
    };
    let (comments, beside) = (table.as_ref().and_then(Item::as_table))
        .map(comments_of)
        .unwrap_or_default();
    let comments = Some(comments).filter(|comments| !comments.is_empty());
    if doc.get("authority").is_none() && comments.is_none() {
        lift_header(doc);
    }
    replace_value(doc.as_table_mut(), "authority", Value::from(url));
    let on = doc.get("shared_on").and_then(Item::as_str);
    if on.is_some_and(|on| one_form(on) == one_form(url)) {
        replace_value(doc.as_table_mut(), "shared_on", Value::from(url));
    }
    if let (Some(comments), Some(mut key)) = (comments, doc.key_mut("authority")) {
        key.leaf_decor_mut().set_prefix(comments);
    }
    if let (Some(beside), Some(value)) = (
        beside,
        doc.get_mut("authority").and_then(Item::as_value_mut),
    ) {
        value.decor_mut().set_suffix(beside);
    }
}

/// The comments of an `[authority]` table hosting on a URL: those above,
/// beside and inside it, a line each, and the one beside its `url`.
fn comments_of(table: &Table) -> (String, Option<String>) {
    let (mut above, mut beside) = (String::new(), None);
    let mut add = |raw: Option<&RawString>| {
        let text = text_of(raw);
        if text.contains('#') {
            above += text.trim_start_matches([' ', '\t']);
            if !above.ends_with('\n') {
                above.push('\n');
            }
        }
    };
    add(table.decor().prefix());
    add(table.decor().suffix());
    for (name, item) in table.iter() {
        add(table.key(name).and_then(|key| key.leaf_decor().prefix()));
        let suffix = item.as_value().and_then(|value| value.decor().suffix());
        match name {
            "url" => beside = Some(text_of(suffix)).filter(|text| text.contains('#')),
            _ => add(suffix),
        }
    }
    (above, beside.map(str::to_string))
}

/// The herds this machine publishes to the authority it joined, by `[shared]`.
pub fn shares(config: &Path) -> Result<BTreeMap<String, Share>> {
    Ok(read(config)?.shared)
}

/// Lists `herd` in `[shared]`, replacing its earlier entry.
pub fn set_share(config: &Path, herd: &str, share: Share) -> Result<()> {
    edit(config, |doc| share_in(doc, herd, share))
}

/// Empties a `[shared]` of `doc`'s that `shared_on` says was written for
/// another authority than the one joined.
fn fit_shared(doc: &mut DocumentMut) {
    let Some(on) = doc.get("shared_on").and_then(Item::as_str).map(one_form) else {
        return;
    };
    let joined = doc.get("authority").and_then(Item::as_str);
    if let Some(url) = joined.filter(|url| one_form(url) != on) {
        let url = url.to_string();
        doc.remove("shared");
        replace_value(doc.as_table_mut(), "shared_on", Value::from(url));
    }
}

fn share_in(doc: &mut DocumentMut, herd: &str, share: Share) -> Result<()> {
    fit_shared(doc);
    let shared = doc
        .entry("shared")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .context("[shared] isn't a table")?;
    replace_value(shared, herd, share.into());
    Ok(())
}

/// Which list of shared herds this machine's own `serve` has in `config`.
#[derive(Debug, PartialEq)]
pub enum ServeList {
    /// None was ever written for it.
    Never,
    /// It had one, and this machine joined another authority since.
    Left,
    Has(BTreeMap<String, Share>),
}

/// The herds shared on this machine's own `serve`.
pub fn serve_list(config: &Path) -> Result<ServeList> {
    let file = read(config)?;
    Ok(match file.shared_on.as_deref() {
        None => ServeList::Never,
        Some(OWN_SERVE) => ServeList::Has(file.shared),
        Some(_) => ServeList::Left,
    })
}

/// Makes `[shared]` the list of this machine's own `serve`, holding
/// `published`, each shared whole. Returns the herds it held for another
/// authority, which it takes off.
pub fn start_sharing(config: &Path, published: &BTreeSet<String>) -> Result<Vec<String>> {
    let mut set_aside = vec![];
    edit(config, |doc| {
        if doc.get("shared_on").and_then(Item::as_str) != Some(OWN_SERVE)
            && let Some(shared) = doc.remove("shared")
        {
            let herds = shared.as_table_like().into_iter().flat_map(|t| t.iter());
            set_aside = herds.map(|(herd, _)| herd.to_string()).collect();
        }
        if doc.get("shared_on").is_none() {
            lift_header(doc);
        }
        replace_value(doc.as_table_mut(), "shared_on", Value::from(OWN_SERVE));
        for herd in published {
            share_in(doc, herd, Share::Whole)?;
        }
        Ok(())
    })?;
    Ok(set_aside)
}

/// Takes `herd` off `[shared]`; whether it was there.
pub fn remove_share(config: &Path, herd: &str) -> Result<bool> {
    Ok(take_share(config, herd, None)?.is_some())
}

/// Moves `old`'s entry in `[shared]` to `new`; whether it had one.
pub fn rename_share(config: &Path, old: &str, new: &str) -> Result<bool> {
    Ok(take_share(config, old, Some(new))?.is_some())
}

/// Takes `herd`'s entry off `[shared]`, to `renamed` when given.
fn take_share(config: &Path, herd: &str, renamed: Option<&str>) -> Result<Option<Share>> {
    let Some(share) = shares(config)?.remove(herd) else {
        return Ok(None);
    };
    edit(config, |doc| {
        let shared = doc.get_mut("shared").and_then(Item::as_table_like_mut);
        let mut emptied = false;
        if let Some(shared) = shared {
            shared.remove(herd);
            emptied = shared.is_empty();
        }
        match renamed {
            Some(renamed) => share_in(doc, renamed, share)?,
            None if emptied => drop(doc.remove("shared")),
            None => {}
        }
        Ok(())
    })?;
    Ok(Some(share))
}

/// Sets `follow` to `herds`, leaving those it lists already where they are.
pub fn set_follow(config: &Path, herds: &BTreeSet<String>) -> Result<()> {
    edit(config, |doc| {
        if doc.get("follow").is_none() {
            lift_header(doc);
            doc.insert("follow", toml_edit::value(toml_edit::Array::new()));
        }
        let list = doc.get_mut("follow").and_then(Item::as_array_mut);
        let list = list.context("follow isn't a list of herds")?;
        list.retain(|herd| herd.as_str().is_some_and(|herd| herds.contains(herd)));
        let listed = |herd: &&String| list.iter().any(|h| h.as_str() == Some(herd.as_str()));
        let new: Vec<&String> = herds.iter().filter(|herd| !listed(herd)).collect();
        list.extend(new.into_iter().map(String::as_str));
        // One on several lines keeps its layout and comments.
        let mut bare = list.clone();
        bare.decor_mut().clear();
        if !bare.to_string().contains(['\n', '#']) {
            list.fmt();
        }
        Ok(())
    })
}

/// Writes `host = "<label>"`, replacing an earlier one.
pub fn set_host(config: &Path, label: &str) -> Result<()> {
    edit(config, |doc| {
        if doc.get("host").is_none() {
            lift_header(doc);
        }
        replace_value(doc.as_table_mut(), "host", Value::from(label));
        Ok(())
    })
}

/// The `[lead_defaults]` table, `None` when `config` has none.
pub fn lead_defaults(config: &Path) -> Result<Option<SwitchValues>> {
    Ok(read(config)?.lead_defaults)
}

/// Whether the shepherd restarts itself after its handoff; on unless set false.
pub fn self_restart(config: &Path) -> Result<bool> {
    Ok(read(config)?
        .shepherd
        .and_then(|s| s.self_restart)
        .unwrap_or(true))
}

/// Minutes the shepherd's self-restart waits for no prompt from the human.
pub fn self_restart_quiet(config: &Path) -> Result<u64> {
    Ok(read(config)?
        .shepherd
        .and_then(|s| s.self_restart_quiet)
        .unwrap_or(SELF_RESTART_QUIET_DEFAULT))
}

pub const SELF_RESTART_QUIET_DEFAULT: u64 = 5;
/// Ends the window before the self-restart's 30-minute give-up, unless a pause
/// in the waiter's checks restarts it.
const QUIET_RANGE: std::ops::RangeInclusive<u64> = 1..=25;

fn check_quiet(minutes: Option<u64>) -> Result<()> {
    match minutes {
        Some(m) if !QUIET_RANGE.contains(&m) => bail!(
            "shepherd.self_restart_quiet must be a whole number of minutes from 1 to 25, got {m}"
        ),
        _ => Ok(()),
    }
}

/// Whether doctor looks up the latest release; on unless set false, which
/// holds even when another key keeps `config` from loading. Off when `config`
/// can't be read or isn't TOML, since it may set it false.
pub fn release_check(config: &Path) -> bool {
    let Ok(file) = read_text(config).and_then(|text| Ok(toml::from_str::<toml::Table>(&text)?))
    else {
        return false;
    };
    let set = file.get("doctor").and_then(|d| d.get("release_check"));
    set.and_then(toml::Value::as_bool) != Some(false)
}

/// Whether the herdr plugin's startup hook runs revive; off unless set.
pub fn revive_on_startup(config: &Path) -> Result<bool> {
    Ok(read(config)?
        .herdr_plugin
        .and_then(|p| p.revive_on_startup)
        .unwrap_or(false))
}

/// `loopherd view`'s palette, with a warning when `config` can't be read
/// or names a theme this build doesn't know; both fall back to the default.
pub fn view_theme(config: &Path) -> (Palette, Option<String>) {
    let theme = match read(config) {
        Ok(file) => file.view.and_then(|v| v.theme),
        Err(e) => return (Palette::default(), Some(format!("{e:#}"))),
    };
    match theme.map(|name| name.parse::<Palette>()) {
        Some(Ok(palette)) => (palette, None),
        Some(Err(e)) => (Palette::default(), Some(format!("view.theme: {e}"))),
        None => (Palette::default(), None),
    }
}

/// How the view and the shepherd share a tab, with a warning when `config`
/// can't be read or names another layout; both fall back to side by side.
pub fn view_layout(config: &Path) -> (Layout, Option<String>) {
    let layout = match read(config) {
        Ok(file) => file.view.and_then(|v| v.layout),
        Err(e) => return (Layout::default(), Some(format!("{e:#}"))),
    };
    match layout.map(|name| name.parse::<Layout>()) {
        Some(Ok(layout)) => (layout, None),
        Some(Err(e)) => (Layout::default(), Some(format!("view.layout: {e}"))),
        None => (Layout::default(), None),
    }
}

/// Writes `[lead_defaults]` with the switches in `on` (comma-separated, or
/// `none`) on and the rest off, keeping the file's other keys and comments.
/// Refuses, changing nothing, when the result would be an invalid config.
pub fn set_lead_defaults(config: &Path, on: &str) -> Result<()> {
    let on = switch_list(on)?;
    set_lead_switches(
        config,
        &SwitchValues::NAMES.map(|name| (name, on.contains(&name))),
    )
}

/// The `[lead_defaults]` that `set_lead_defaults(config, on)` would leave. An
/// unreadable `config` counts as setting nothing, so a set can repair it.
pub fn lead_defaults_after_set(config: &Path, on: &str) -> Result<SwitchValues> {
    let on = switch_list(on)?;
    let mut defaults = lead_defaults(config).ok().flatten().unwrap_or_default();
    for name in SwitchValues::NAMES {
        defaults.set(name, on.contains(&name));
    }
    Ok(defaults)
}

/// Sets each named switch in `[lead_defaults]`, leaving the others as they are.
pub fn set_lead_switches(config: &Path, switches: &[(&str, bool)]) -> Result<()> {
    edit(config, |doc| {
        let table = doc
            .entry("lead_defaults")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut()
            .context("lead_defaults is not a table")?;
        herd::rename_new_cards(table);
        for &(name, on) in switches {
            replace_value(table, name, Value::from(on));
        }
        Ok(())
    })
}

/// Renames `[lead_defaults]`'s `new_cards` to `new_tasks` where it stands,
/// keeping its comments; false, writing nothing, when it has none. Refuses
/// a table that also sets `new_tasks`.
pub fn rename_new_cards(config: &Path) -> Result<bool> {
    let doc: DocumentMut = read_text(config)?
        .parse()
        .with_context(|| config.display().to_string())?;
    let has = (doc.get("lead_defaults").and_then(Item::as_table_like))
        .is_some_and(|table| table.contains_key(herd::NEW_CARDS));
    if has {
        edit(config, |doc| {
            if let Some(table) = doc
                .get_mut("lead_defaults")
                .and_then(Item::as_table_like_mut)
            {
                herd::rename_new_cards(table);
            }
            Ok(())
        })?;
    }
    Ok(has)
}

/// The keys `config get`, `set` and `unset` take.
pub const KEYS: [&str; 11] = [
    "context_window",
    "default_context_limit",
    "shepherd.context_limit",
    "shepherd.self_restart",
    "shepherd.self_restart_quiet",
    "herdr_plugin.revive_on_startup",
    "doctor.release_check",
    "lead_defaults.review_rounds",
    "lead_defaults.regate_rounds",
    "view.theme",
    "view.layout",
];

/// `key`'s value in `config`, `None` when unset.
pub fn get(config: &Path, key: &str) -> Result<Option<String>> {
    let file = read(config)?;
    let number = match known(key)? {
        "view.theme" => return Ok(file.view.and_then(|v| v.theme)),
        "view.layout" => return Ok(file.view.and_then(|v| v.layout)),
        "default_context_limit" => return Ok(file.default_context_limit.map(|l| l.to_string())),
        "shepherd.context_limit" => {
            return Ok(file
                .shepherd
                .and_then(|s| s.context_limit)
                .map(|l| l.to_string()));
        }
        "shepherd.self_restart" => {
            return Ok(file
                .shepherd
                .and_then(|s| s.self_restart)
                .map(|on| on.to_string()));
        }
        "shepherd.self_restart_quiet" => file.shepherd.and_then(|s| s.self_restart_quiet),
        "herdr_plugin.revive_on_startup" => {
            return Ok(file
                .herdr_plugin
                .and_then(|p| p.revive_on_startup)
                .map(|on| on.to_string()));
        }
        "doctor.release_check" => {
            return Ok(file
                .doctor
                .and_then(|d| d.release_check)
                .map(|on| on.to_string()));
        }
        "context_window" => file.context_window,
        "lead_defaults.regate_rounds" => file
            .lead_defaults
            .and_then(|d| d.regate_rounds)
            .map(u64::from),
        key if let Some(model) = model_of(key) => file.context_windows.get(model).copied(),
        _ => file
            .lead_defaults
            .and_then(|d| d.review_rounds)
            .map(|rounds| rounds.get().into()),
    };
    Ok(number.map(|n| n.to_string()))
}

/// Writes `key = value`, keeping the file's other keys and comments.
/// Refuses, changing nothing, an unknown key, an unknown theme or layout, or
/// a value under the minimum.
pub fn set(config: &Path, key: &str, value: &str) -> Result<()> {
    let key = known(key)?;
    let value = match key {
        "view.theme" => Value::from(
            value
                .trim()
                .parse::<Palette>()
                .map_err(anyhow::Error::msg)?
                .name(),
        ),
        "view.layout" => Value::from(
            value
                .trim()
                .parse::<Layout>()
                .map_err(anyhow::Error::msg)?
                .name(),
        ),
        "shepherd.self_restart" | "herdr_plugin.revive_on_startup" | "doctor.release_check" => {
            Value::from(switch(key, value)?)
        }
        "shepherd.self_restart_quiet" => Value::from(quiet_minutes(key, value)?),
        key if key == "context_window" || model_of(key).is_some() => {
            Value::from(as_i64(key, context::tokens(key, value)?)?)
        }
        "default_context_limit" | "shepherd.context_limit" => match context::limit(key, value)? {
            Limit::Tokens(tokens) => Value::from(as_i64(key, tokens)?),
            percent => Value::from(percent.to_string()),
        },
        _ => Value::from(whole_number(key, value)?),
    };
    edit(config, |doc| {
        let (table, name) = match key.split_once('.') {
            Some((table, name)) => (
                doc.entry(table)
                    .or_insert_with(|| Item::Table(Table::new()))
                    .as_table_like_mut()
                    .with_context(|| format!("{table} is not a table"))?,
                name,
            ),
            None => {
                if doc.get(key).is_none() {
                    lift_header(doc);
                }
                (doc.as_table_mut() as &mut dyn TableLike, key)
            }
        };
        replace_value(table, name, value);
        Ok(())
    })
}

pub fn switch(key: &str, value: &str) -> Result<bool> {
    match value.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("{key} must be true or false, got {value:?}"),
    }
}

fn quiet_minutes(key: &str, value: &str) -> Result<i64> {
    match value.trim().parse::<u64>() {
        Ok(m) if QUIET_RANGE.contains(&m) => as_i64(key, m),
        _ => bail!("{key} must be a whole number of minutes from 1 to 25, got {value:?}"),
    }
}

fn whole_number(key: &str, value: &str) -> Result<i64> {
    let number: u64 = value
        .trim()
        .replace('_', "")
        .parse()
        .with_context(|| format!("{key} must be a whole number of rounds, got {value:?}"))?;
    as_i64(key, number)
}

/// `number` as a TOML integer, refused when it's too big for one.
pub fn as_i64(key: &str, number: u64) -> Result<i64> {
    i64::try_from(number).with_context(|| format!("{key}: {number} is too big"))
}

/// Removes `key`, and its table once it's empty; false when `key` was unset.
pub fn unset(config: &Path, key: &str) -> Result<bool> {
    let key = known(key)?;
    if get(config, key)?.is_none() {
        return Ok(false);
    }
    edit(config, |doc| {
        match key.split_once('.') {
            Some((table, name)) => {
                let root = doc.as_table_mut();
                let only_key = root
                    .get(table)
                    .and_then(Item::as_table_like)
                    .is_some_and(|t| t.len() == 1 && t.contains_key(name));
                match root.get_mut(table) {
                    Some(Item::Table(t)) if !t.is_dotted() => {
                        let mut comment = remove_key(t, name);
                        let position = t.position();
                        if t.is_empty() {
                            comment = comment_in(t.decor().prefix()) + &comment;
                            doc.remove(table);
                        }
                        place_comment(doc, position, &comment);
                    }
                    // An inline or dotted table is one root line, kept or removed whole.
                    _ if only_key => {
                        let comment = remove_key(root, table);
                        place_comment(doc, None, &comment);
                    }
                    Some(item) => {
                        if let Some(t) = item.as_table_like_mut() {
                            t.remove(name);
                        }
                    }
                    None => {}
                }
            }
            None => {
                let comment = remove_key(doc.as_table_mut(), key);
                place_comment(doc, None, &comment);
            }
        }
        Ok(())
    })?;
    Ok(true)
}

/// Removes `name` from `table`, moving the comment lines above it onto the
/// next key's line; returns them when no line follows.
fn remove_key(table: &mut Table, name: &str) -> String {
    let comment = line_comment(table, name);
    let next = table
        .iter()
        .filter(|(_, item)| is_line(item))
        .map(|(k, _)| k)
        .skip_while(|k| *k != name)
        .nth(1)
        .map(str::to_string);
    table.remove(name);
    match next {
        Some(next) => {
            prepend_comment(table, &next, &comment);
            String::new()
        }
        None => comment,
    }
}

/// Whether `item` prints as a `key = value` line among its table's keys.
fn is_line(item: &Item) -> bool {
    item.is_value() || item.as_table().is_some_and(Table::is_dotted)
}

/// The comment above `name`'s line, which a dotted table keeps on its first key.
fn line_comment(table: &Table, name: &str) -> String {
    match table
        .get(name)
        .and_then(Item::as_table)
        .filter(|t| t.is_dotted())
    {
        Some(dotted) => dotted
            .iter()
            .next()
            .map(|(first, _)| line_comment(dotted, first))
            .unwrap_or_default(),
        None => table
            .key(name)
            .map(|k| comment_in(k.leaf_decor().prefix()))
            .unwrap_or_default(),
    }
}

fn prepend_comment(table: &mut Table, name: &str, comment: &str) {
    if let Some(dotted) = table
        .get_mut(name)
        .and_then(Item::as_table_mut)
        .filter(|t| t.is_dotted())
    {
        let first = dotted.iter().next().map(|(k, _)| k.to_string());
        if let Some(first) = first {
            prepend_comment(dotted, &first, comment);
        }
        return;
    }
    if let Some(mut key) = table.key_mut(name) {
        let decor = key.leaf_decor_mut();
        let own = text_of(decor.prefix()).to_string();
        decor.set_prefix(format!("{comment}{own}"));
    }
}

/// Puts `comment` above the first table after `position` (any table when
/// `None`), or at the end of the file when there's none.
fn place_comment(doc: &mut DocumentMut, position: Option<isize>, comment: &str) {
    if comment.is_empty() {
        return;
    }
    let after = position.unwrap_or(isize::MIN);
    let next = doc
        .as_table_mut()
        .iter_mut()
        .filter_map(|(_, item)| item.as_table_mut())
        .filter(|table| table.position().is_some_and(|p| p > after))
        .min_by_key(|table| table.position());
    match next {
        Some(table) => {
            let own = text_of(table.decor().prefix()).to_string();
            table.decor_mut().set_prefix(format!("{comment}{own}"));
        }
        None => {
            let own = text_of(Some(doc.trailing())).to_string();
            doc.set_trailing(format!("{comment}{own}"));
        }
    }
}

/// `prefix` when it holds a comment; blank lines alone aren't kept.
fn comment_in(prefix: Option<&RawString>) -> String {
    let text = text_of(prefix);
    match text.contains('#') {
        true => text.to_string(),
        false => String::new(),
    }
}

fn text_of(raw: Option<&RawString>) -> &str {
    raw.and_then(RawString::as_str).unwrap_or_default()
}

/// A file with tables and no root keys keeps its header comment in the first
/// table's decor, so a new root key would land above it: move the comment
/// lines before that table's last blank line, or all of them when there's
/// none, to the doc's own prefix.
fn lift_header(doc: &mut DocumentMut) {
    if doc.iter().any(|(_, item)| item.is_value()) {
        return;
    }
    let first = doc
        .as_table_mut()
        .iter_mut()
        .filter_map(|(_, item)| item.as_table_mut())
        .min_by_key(|table| table.position());
    let Some(table) = first else {
        return;
    };
    let prefix = text_of(table.decor().prefix()).to_string();
    let split = match prefix.rfind("\n\n") {
        Some(blank) => blank + 1,
        None if prefix.contains('#') => prefix.len(),
        None => return,
    };
    table.decor_mut().set_prefix(&prefix[split..]);
    doc.decor_mut().set_prefix(&prefix[..split]);
}

fn known(key: &str) -> Result<&str> {
    match KEYS.contains(&key) || model_of(key).is_some() {
        true => Ok(key),
        false => bail!(
            "unknown key {key:?}: name one of {}, or context_windows.<model>",
            KEYS.join(", ")
        ),
    }
}

/// The model `key` sets a window for, when it is `context_windows.<model>`.
fn model_of(key: &str) -> Option<&str> {
    key.strip_prefix("context_windows.")
        .filter(|model| !model.is_empty())
}

/// Sets `name` to `value`, keeping the comments around an old value.
fn replace_value(table: &mut dyn TableLike, name: &str, mut value: Value) {
    match table.get_mut(name).and_then(Item::as_value_mut) {
        Some(old) => {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        }
        None => {
            table.insert(name, Item::Value(value));
        }
    }
}

/// Applies `change` to `config` through its symlinks, refusing, changing
/// nothing, a result that isn't a valid config.
fn edit(config: &Path, change: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    let config = &link_target(config)?;
    let original = read_text(config)?;
    let mut doc: DocumentMut = original
        .parse()
        .with_context(|| config.display().to_string())?;
    if doc.is_empty() {
        // A comment-only file parses as trailing text, which would print after anything added.
        let mut comments = doc.trailing().as_str().unwrap_or_default().to_string();
        if !comments.trim().is_empty() && !comments.ends_with("\n\n") {
            comments.push('\n');
        }
        doc.set_trailing("");
        doc.decor_mut().set_prefix(comments);
    }
    change(&mut doc)?;
    let text = line_ending::restore(&original, &doc.to_string());
    check(&text).with_context(|| format!("refused, {} is unchanged", config.display()))?;
    let written = || format!("write {}", config.display());
    let dir = config.parent().context("config.toml has no directory")?;
    fs::create_dir_all(dir).with_context(written)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).with_context(written)?;
    temp.write_all(text.as_bytes()).with_context(written)?;
    if let Ok(meta) = fs::metadata(config) {
        temp.as_file()
            .set_permissions(meta.permissions())
            .with_context(written)?;
    }
    replace::persist(temp.into_temp_path(), config).with_context(written)
}

/// The file at the end of `path`'s symlinks, existing or not: renaming over
/// a symlink would replace it, so writes go to its target.
fn link_target(path: &Path) -> Result<PathBuf> {
    let mut path = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target =
                    fs::read_link(&path).with_context(|| format!("read {}", path.display()))?;
                path = path.parent().unwrap_or(Path::new("")).join(target);
            }
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        }
    }
    bail!("{}: too many levels of symlinks", path.display())
}

fn switch_list(list: &str) -> Result<Vec<&str>> {
    if list.trim() == "none" {
        return Ok(vec![]);
    }
    list.split(',')
        .map(str::trim)
        .map(|name| match SwitchValues::NAMES.contains(&name) {
            true => Ok(name),
            false => bail!(
                "unknown switch {name:?}: name some of {}, or none",
                SwitchValues::NAMES.join(", ")
            ),
        })
        .collect()
}

fn read_text(config: &Path) -> Result<String> {
    match fs::read_to_string(config) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", config.display())),
    }
}

fn check(text: &str) -> Result<ConfigFile> {
    herd::one_new_tasks(text, "lead_defaults")?;
    let mut file: ConfigFile = toml::from_str(text)?;
    let shepherd = file.shepherd.as_ref().and_then(|s| s.context_limit);
    check_limit("default_context_limit", file.default_context_limit)?;
    check_tokens("context_window", file.context_window)?;
    for (model, &tokens) in &file.context_windows {
        check_tokens(&format!("context_windows.{model}"), Some(tokens))?;
    }
    check_limit("shepherd.context_limit", shepherd)?;
    check_quiet(file.shepherd.as_ref().and_then(|s| s.self_restart_quiet))?;
    for (herd, shepherd) in &file.shepherds {
        context::named_shepherd(shepherd).with_context(|| format!("shepherds.{herd}"))?;
    }
    if let Some((herd, max)) = file.max.iter().find(|(_, max)| **max < 1) {
        bail!("max.{herd} must be at least 1, got {max}");
    }
    let elsewhere = |on: &String| one_form(on) != one_form(file.shares_on());
    if file.shared_on.as_ref().is_some_and(elsewhere) {
        file.shared.clear();
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(text: Option<&str>) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loopherd/config.toml");
        if let Some(text) = text {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
        }
        (dir, path)
    }

    fn only_on(merge: bool, install: bool) -> SwitchValues {
        SwitchValues {
            merge: Some(merge),
            install: Some(install),
            rebase: Some(false),
            new_tasks: Some(false),
            design_escalation: Some(false),
            blocked_dialogs: Some(false),
            follow_ups_ready: Some(false),
            review_rounds: None,
            regate_rounds: None,
        }
    }

    #[test]
    fn revive_on_startup_is_off_unless_the_herdr_plugin_table_turns_it_on() {
        for (text, on) in [
            (None, false),
            (Some("context_window = 1000000\n"), false),
            (Some("[herdr_plugin]\n"), false),
            (Some("[herdr_plugin]\nrevive_on_startup = false\n"), false),
            (Some("[herdr_plugin]\nrevive_on_startup = true\n"), true),
        ] {
            let (_dir, path) = config_with(text);
            assert_eq!(revive_on_startup(&path).unwrap(), on, "{text:?}");
        }
    }

    #[test]
    fn a_misspelled_or_mistyped_herdr_plugin_key_is_refused() {
        for (text, wrong) in [
            (
                "[herdr_plugin]\nrevive_on_start = true\n",
                "revive_on_start",
            ),
            (
                "[herdr_plugin]\nrevive_on_startup = \"yes\"\n",
                "revive_on_startup",
            ),
        ] {
            let (_dir, path) = config_with(Some(text));
            let error = format!("{:#}", revive_on_startup(&path).unwrap_err());
            assert!(error.contains(wrong), "{error}");
        }
    }

    #[test]
    fn a_config_without_lead_defaults_has_none() {
        let (_dir, path) = config_with(Some("context_window = 1000000\n"));
        assert_eq!(lead_defaults(&path).unwrap(), None);
        let (_dir, missing) = config_with(None);
        assert_eq!(lead_defaults(&missing).unwrap(), None);
    }

    #[test]
    fn setting_lead_defaults_writes_every_switch_and_keeps_the_rest_of_the_file() {
        let (_dir, path) = config_with(Some(
            "# my limits\ncontext_window = 1000000 # big\n\n[shepherd]\ncontext_limit = 400000\n",
        ));

        set_lead_defaults(&path, "merge, install").unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with(
                "# my limits\ncontext_window = 1000000 # big\n\n[shepherd]\ncontext_limit = 400000\n"
            ),
            "{text}"
        );
        assert_eq!(lead_defaults(&path).unwrap(), Some(only_on(true, true)));
    }

    #[test]
    fn lead_defaults_set_and_read_beside_a_notify_table() {
        let (_dir, path) = config_with(Some("[notify]\nenabled = true\ncommand = 'n {text}'\n"));

        set_lead_defaults(&path, "merge").unwrap();

        assert_eq!(lead_defaults(&path).unwrap(), Some(only_on(true, false)));
        assert!(fs::read_to_string(&path).unwrap().starts_with("[notify]\n"));
    }

    #[test]
    fn setting_lead_defaults_again_replaces_them_keeping_their_comments() {
        let (_dir, path) = config_with(Some(
            "[lead_defaults] # how free leads are\nmerge = true # yes\nrebase = true\n",
        ));

        set_lead_defaults(&path, "none").unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("[lead_defaults] # how free leads are\nmerge = false # yes\n"),
            "{text}"
        );
        assert_eq!(lead_defaults(&path).unwrap(), Some(only_on(false, false)));
    }

    #[test]
    fn setting_lead_defaults_keeps_comment_lines_above_existing_switches() {
        let (_dir, path) = config_with(Some("[lead_defaults]\n# lets leads merge\nmerge = true\n"));

        set_lead_defaults(&path, "none").unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("[lead_defaults]\n# lets leads merge\nmerge = false\n"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn setting_lead_defaults_through_a_symlink_writes_its_target() {
        let (dir, target) = config_with(Some("context_window = 1000000\n"));
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        set_lead_defaults(&link, "merge").unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(lead_defaults(&target).unwrap().unwrap().merge, Some(true));
    }

    #[cfg(unix)]
    #[test]
    fn setting_lead_defaults_through_a_dangling_symlink_creates_its_target() {
        let (dir, _) = config_with(None);
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink("dotfiles/loopherd.toml", &link).unwrap();

        set_lead_defaults(&link, "merge").unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let target = dir.path().join("dotfiles/loopherd.toml");
        assert_eq!(lead_defaults(&target).unwrap().unwrap().merge, Some(true));
    }

    #[cfg(unix)]
    #[test]
    fn setting_lead_defaults_keeps_the_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, path) = config_with(Some("context_window = 1000000\n"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        set_lead_defaults(&path, "merge").unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    #[cfg(windows)]
    #[test]
    fn setting_lead_defaults_waits_out_a_brief_reader_of_the_file() {
        let (_dir, path) = config_with(Some("context_window = 1000000\n"));

        replace::while_briefly_read(&path, || set_lead_defaults(&path, "merge")).unwrap();

        assert_eq!(lead_defaults(&path).unwrap().unwrap().merge, Some(true));
    }

    #[test]
    fn setting_lead_defaults_creates_the_file_and_its_directory() {
        let (_dir, path) = config_with(None);

        set_lead_defaults(&path, "rebase").unwrap();

        assert_eq!(lead_defaults(&path).unwrap().unwrap().rebase, Some(true));
    }

    #[test]
    fn setting_lead_defaults_in_a_crlf_file_writes_crlf() {
        let (_dir, path) = config_with(Some("# mine\r\ncontext_window = 1000000\r\n"));

        set_lead_defaults(&path, "merge").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\r\ncontext_window = 1000000\r\n\r\n[lead_defaults]\r\n\
             merge = true\r\ninstall = false\r\nrebase = false\r\nnew_tasks = false\r\n\
             design_escalation = false\r\nblocked_dialogs = false\r\nfollow_ups_ready = false\r\n"
        );
    }

    #[test]
    fn a_refused_lead_defaults_edit_leaves_a_crlf_files_bytes() {
        let (_dir, path) = config_with(Some("# mine\r\ncontext_window = 1\r\n"));
        let err = format!("{:#}", set_lead_defaults(&path, "merge").unwrap_err());
        assert!(err.contains("context_window"), "{err}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\r\ncontext_window = 1\r\n"
        );
    }

    #[test]
    fn an_unknown_switch_or_an_invalid_file_is_refused_and_changes_nothing() {
        let (_dir, path) = config_with(Some("context_window = 1\n"));
        for list in ["merj", "", "none,merge"] {
            let err = format!("{:#}", set_lead_defaults(&path, list).unwrap_err());
            assert!(err.contains("switch"), "{list}: {err}");
        }
        let err = format!("{:#}", set_lead_defaults(&path, "merge").unwrap_err());
        assert!(err.contains("context_window"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "context_window = 1\n");
    }

    #[test]
    fn lead_defaults_setting_new_tasks_and_new_cards_are_refused_naming_both() {
        let (_dir, path) = config_with(Some(
            "[lead_defaults]\nnew_tasks = true\nnew_cards = false\n",
        ));
        let err = format!("{:#}", read(&path).unwrap_err());
        assert!(
            err.contains(
                "lead_defaults: set one of new_tasks and new_cards, its old name, not both"
            ),
            "{err}"
        );
    }

    #[test]
    fn writing_lead_defaults_renames_new_cards_in_place_keeping_its_comments() {
        let (_dir, path) = config_with(Some(
            "[lead_defaults]\nmerge = true\n# file follow-ups\nnew_cards = true # mine\nrebase = true\n",
        ));
        set_lead_switches(&path, &[("merge", false)]).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[lead_defaults]\nmerge = false\n# file follow-ups\nnew_tasks = true # mine\nrebase = true\n"
        );
        set_lead_switches(&path, &[("new_tasks", false)]).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("\nnew_tasks = false # mine\n")
        );
    }

    #[test]
    fn renaming_new_cards_beside_new_tasks_is_refused_and_keeps_both() {
        let both = "[lead_defaults]\nnew_tasks = false\nnew_cards = true # mine\n";
        let (_dir, path) = config_with(Some(both));
        let err = format!("{:#}", rename_new_cards(&path).unwrap_err());
        assert!(err.contains("set one of new_tasks and new_cards"), "{err}");
        let err = format!(
            "{:#}",
            set_lead_switches(&path, &[("merge", true)]).unwrap_err()
        );
        assert!(err.contains("set one of new_tasks and new_cards"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), both);
    }

    #[test]
    fn renaming_new_cards_reports_whether_there_was_one() {
        let (_dir, path) = config_with(Some("[lead_defaults]\nnew_cards = false\n"));
        assert!(rename_new_cards(&path).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[lead_defaults]\nnew_tasks = false\n"
        );
        assert!(!rename_new_cards(&path).unwrap());
        let (_dir, missing) = config_with(None);
        assert!(!rename_new_cards(&missing).unwrap());
        assert!(!missing.exists());
    }
}

#[cfg(test)]
mod key_tests {
    use std::num::NonZeroU32;

    use super::*;

    fn config_with(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        (dir, path)
    }

    #[test]
    fn each_key_round_trips_through_set_get_and_unset() {
        let (_dir, path) = config_with("");
        for key in [
            "default_context_limit",
            "context_window",
            "shepherd.context_limit",
        ] {
            assert_eq!(get(&path, key).unwrap(), None, "{key}");
            set(&path, key, "300000").unwrap();
            assert_eq!(get(&path, key).unwrap().as_deref(), Some("300000"), "{key}");
            assert!(unset(&path, key).unwrap(), "{key}");
            assert_eq!(get(&path, key).unwrap(), None, "{key}");
            assert!(!unset(&path, key).unwrap(), "{key}");
        }
    }

    #[test]
    fn self_restart_round_trips_through_set_get_and_unset_and_is_on_unless_set_false() {
        let (_dir, path) = config_with("[shepherd]\ncontext_limit = 300000\n");
        assert!(self_restart(&path).unwrap());
        assert_eq!(get(&path, "shepherd.self_restart").unwrap(), None);

        set(&path, "shepherd.self_restart", "false").unwrap();
        assert!(!self_restart(&path).unwrap());
        assert_eq!(
            get(&path, "shepherd.self_restart").unwrap().as_deref(),
            Some("false")
        );

        set(&path, "shepherd.self_restart", "true").unwrap();
        assert!(self_restart(&path).unwrap());
        assert_eq!(
            get(&path, "shepherd.self_restart").unwrap().as_deref(),
            Some("true")
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[shepherd]\ncontext_limit = 300000\nself_restart = true\n"
        );

        assert!(unset(&path, "shepherd.self_restart").unwrap());
        assert_eq!(get(&path, "shepherd.self_restart").unwrap(), None);
        assert!(self_restart(&path).unwrap());
    }

    #[test]
    fn release_check_round_trips_through_set_get_and_unset_and_takes_only_a_boolean() {
        let (_dir, path) = config_with("");
        let key = "doctor.release_check";
        assert_eq!(get(&path, key).unwrap(), None);
        set(&path, key, "false").unwrap();
        assert_eq!(get(&path, key).unwrap().as_deref(), Some("false"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[doctor]\nrelease_check = false\n"
        );
        assert!(set(&path, key, "no").is_err());
        assert!(unset(&path, key).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "");

        let (_dir, path) = config_with("[doctor]\nrelease_check = \"off\"\n");
        let error = format!("{:#}", read(&path).unwrap_err());
        assert!(error.contains("release_check"), "{error}");
    }

    #[test]
    fn revive_on_startup_round_trips_through_set_get_and_unset() {
        let (_dir, path) = config_with("");
        let key = "herdr_plugin.revive_on_startup";
        assert_eq!(get(&path, key).unwrap(), None);

        set(&path, key, "true").unwrap();
        assert!(revive_on_startup(&path).unwrap());
        assert_eq!(get(&path, key).unwrap().as_deref(), Some("true"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[herdr_plugin]\nrevive_on_startup = true\n"
        );
        set(&path, key, "false").unwrap();
        assert_eq!(get(&path, key).unwrap().as_deref(), Some("false"));
        assert!(set(&path, key, "yes").is_err());

        assert!(unset(&path, key).unwrap());
        assert_eq!(get(&path, key).unwrap(), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn self_restart_quiet_round_trips_and_is_5_minutes_unless_set() {
        let (_dir, path) = config_with("[shepherd]\nself_restart = true\n");
        let key = "shepherd.self_restart_quiet";
        assert_eq!(self_restart_quiet(&path).unwrap(), 5);
        assert_eq!(get(&path, key).unwrap(), None);

        set(&path, key, "2").unwrap();
        assert_eq!(self_restart_quiet(&path).unwrap(), 2);
        assert_eq!(get(&path, key).unwrap().as_deref(), Some("2"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[shepherd]\nself_restart = true\nself_restart_quiet = 2\n"
        );

        assert!(unset(&path, key).unwrap());
        assert_eq!(self_restart_quiet(&path).unwrap(), 5);
    }

    #[test]
    fn self_restart_quiet_takes_1_to_25_minutes() {
        let (_dir, path) = config_with("");
        let key = "shepherd.self_restart_quiet";
        for good in ["1", "25"] {
            set(&path, key, good).unwrap();
        }
        for bad in ["0", "26", "-1", "five"] {
            let e = set(&path, key, bad).unwrap_err();
            assert_eq!(
                format!("{e:#}"),
                format!(
                    "shepherd.self_restart_quiet must be a whole number of minutes from 1 to 25, got {bad:?}"
                )
            );
        }
        assert_eq!(get(&path, key).unwrap().as_deref(), Some("25"));

        for text in ["0", "26", "5.5", "\"5\""] {
            let (_dir, path) = config_with(&format!("[shepherd]\nself_restart_quiet = {text}\n"));
            let e = format!("{:#}", read(&path).unwrap_err());
            assert!(e.contains("self_restart_quiet"), "{text}: {e}");
        }
    }

    #[test]
    fn self_restart_takes_only_true_or_false() {
        let (_dir, path) = config_with("");
        let e = set(&path, "shepherd.self_restart", "yes").unwrap_err();
        assert_eq!(
            format!("{e:#}"),
            "shepherd.self_restart must be true or false, got \"yes\""
        );
        let (_dir, path) = config_with("[shepherd]\nself_restart = 1\n");
        assert!(read(&path).is_err());
    }

    #[test]
    fn lead_review_rounds_round_trip_through_set_get_and_unset() {
        let (_dir, path) = config_with("[lead_defaults]\nmerge = true\n");
        let key = "lead_defaults.review_rounds";
        set(&path, key, "5").unwrap();
        assert_eq!(get(&path, key).unwrap().as_deref(), Some("5"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[lead_defaults]\nmerge = true\nreview_rounds = 5\n"
        );
        assert!(unset(&path, key).unwrap());
        assert_eq!(get(&path, key).unwrap(), None);
        assert_eq!(lead_defaults(&path).unwrap().unwrap().merge, Some(true));
    }

    #[test]
    fn lead_regate_rounds_take_zero_and_round_trip_through_set_get_and_unset() {
        let (_dir, path) = config_with("[lead_defaults]\nmerge = true\n");
        let key = "lead_defaults.regate_rounds";
        set(&path, key, "0").unwrap();
        assert_eq!(get(&path, key).unwrap().as_deref(), Some("0"));
        assert_eq!(
            lead_defaults(&path).unwrap().unwrap().regate_rounds,
            Some(0)
        );
        assert!(unset(&path, key).unwrap());
        assert_eq!(get(&path, key).unwrap(), None);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[lead_defaults]\nmerge = true\n"
        );
    }

    #[test]
    fn setting_lead_defaults_keeps_their_review_rounds() {
        let (_dir, path) = config_with("[lead_defaults]\nreview_rounds = 4\nmerge = true\n");

        set_lead_defaults(&path, "install").unwrap();

        let defaults = lead_defaults(&path).unwrap().unwrap();
        assert_eq!(defaults.review_rounds.map(NonZeroU32::get), Some(4));
        assert_eq!(
            (defaults.merge, defaults.install),
            (Some(false), Some(true))
        );
    }

    #[test]
    fn setting_a_key_keeps_the_files_comments_and_layout() {
        let (_dir, path) = config_with(
            "# my limits\ncontext_window = 1000000 # big\n\n[shepherd] # me\ncontext_limit = 400000 # mine\n",
        );

        set(&path, "context_window", "500000").unwrap();
        set(&path, "shepherd.context_limit", "300000").unwrap();
        set(&path, "default_context_limit", "200000").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# my limits\ncontext_window = 500000 # big\ndefault_context_limit = 200000\n\n\
             [shepherd] # me\ncontext_limit = 300000 # mine\n"
        );
    }

    #[test]
    fn setting_and_unsetting_keys_in_a_crlf_file_keeps_crlf() {
        let (_dir, path) = config_with("# my limits\r\ncontext_window = 1000000 # big\r\n");

        set(&path, "context_window", "500000").unwrap();
        set(&path, "shepherd.context_limit", "300000").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# my limits\r\ncontext_window = 500000 # big\r\n\r\n[shepherd]\r\ncontext_limit = 300000\r\n"
        );

        assert!(unset(&path, "context_window").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# my limits\r\n\r\n[shepherd]\r\ncontext_limit = 300000\r\n"
        );
    }

    #[test]
    fn a_root_key_set_after_a_table_keeps_a_leading_comment_first() {
        let (_dir, path) = config_with("# mine\n\n[lead_defaults]\nmerge = true\n");

        set(&path, "context_window", "1000000").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\ncontext_window = 1000000\n\n[lead_defaults]\nmerge = true\n"
        );
    }

    #[test]
    fn unset_keeps_the_comment_above_an_inline_or_dotted_shepherd_line() {
        for (text, left) in [
            (
                "# a\nshepherd = { context_limit = 100000 }\ncontext_window = 1000000\n",
                "# a\ncontext_window = 1000000\n",
            ),
            (
                "# a\nshepherd.context_limit = 100000\n# b\ncontext_window = 1000000\n\n[notify]\nenabled = false\n",
                "# a\n# b\ncontext_window = 1000000\n\n[notify]\nenabled = false\n",
            ),
            (
                "context_window = 1000000\n# a\nshepherd.context_limit = 100000\n\n[notify]\nenabled = false\n",
                "context_window = 1000000\n# a\n\n[notify]\nenabled = false\n",
            ),
        ] {
            let (_dir, path) = config_with(text);

            unset(&path, "shepherd.context_limit").unwrap();

            assert_eq!(fs::read_to_string(&path).unwrap(), left, "{text:?}");
        }
    }

    #[test]
    fn unsetting_a_root_key_moves_its_comment_onto_a_dotted_line_after_it() {
        let (_dir, path) =
            config_with("# a\ncontext_window = 1000000\n# b\nshepherd.context_limit = 100000\n");

        unset(&path, "context_window").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# a\n# b\nshepherd.context_limit = 100000\n"
        );
    }

    #[test]
    fn a_header_comment_with_no_blank_line_after_it_stays_first() {
        let text = "# loopherd config\n[lead_defaults]\nmerge = true\n";
        let (_dir, path) = config_with(text);

        set(&path, "context_window", "1000000").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# loopherd config\ncontext_window = 1000000\n[lead_defaults]\nmerge = true\n"
        );
        unset(&path, "context_window").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn set_then_unset_leaves_the_file_as_it_was() {
        for text in [
            "",
            "# top\n\n[notify] # n\nenabled = false\n",
            "# mine\n[notify]\nenabled = false\n",
            "# mine\ndefault_context_limit = 150000\n",
            "default_context_limit = 150000 # mine\n\n[notify]\nenabled = false\n",
        ] {
            let (_dir, path) = config_with(text);

            set(&path, "context_window", "1000000").unwrap();
            unset(&path, "context_window").unwrap();
            set(&path, "shepherd.context_limit", "100000").unwrap();
            unset(&path, "shepherd.context_limit").unwrap();

            assert_eq!(fs::read_to_string(&path).unwrap(), text, "{text:?}");
        }
    }

    #[test]
    fn unset_keeps_the_comment_above_the_key_it_removes() {
        for (text, left) in [
            (
                "# my limits: tuned for opus 1M\ncontext_window = 1000000\n",
                "# my limits: tuned for opus 1M\n",
            ),
            (
                "# window\ncontext_window = 1000000\n# limit\ndefault_context_limit = 150000\n",
                "# window\n# limit\ndefault_context_limit = 150000\n",
            ),
            (
                "# window\ncontext_window = 1000000\n\n[notify]\nenabled = false\n",
                "# window\n\n[notify]\nenabled = false\n",
            ),
            (
                "[shepherd]\n# tuned\ncontext_limit = 100000\n\n# n\n[notify]\nenabled = false\n",
                "# tuned\n\n# n\n[notify]\nenabled = false\n",
            ),
            (
                "[notify]\nenabled = false\n\n# the shepherd\n[shepherd]\n# tuned\ncontext_limit = 100000\n",
                "[notify]\nenabled = false\n\n# the shepherd\n# tuned\n",
            ),
        ] {
            let (_dir, path) = config_with(text);
            let key = match text.contains("[shepherd]") {
                true => "shepherd.context_limit",
                false => "context_window",
            };

            unset(&path, key).unwrap();

            assert_eq!(fs::read_to_string(&path).unwrap(), left, "{text:?}");
        }
    }

    #[test]
    fn a_comment_only_file_keeps_its_comment_first() {
        let (_dir, path) = config_with("# mine\n");

        set_lead_defaults(&path, "merge").unwrap();
        set(&path, "context_window", "1000000").unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# mine\ncontext_window = 1000000\n\n[lead_defaults]\nmerge = true\n"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn setting_a_key_through_a_symlink_writes_its_target() {
        let (dir, target) = config_with("context_window = 1000000\n");
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        set(&link, "context_window", "500000").unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            get(&target, "context_window").unwrap().as_deref(),
            Some("500000")
        );
    }

    #[test]
    fn an_unknown_key_or_a_bad_value_is_refused_and_changes_nothing() {
        let text = "context_window = 1000000\n";
        let (_dir, path) = config_with(text);
        for (key, value, says) in [
            ("context_windw", "300000", "unknown key"),
            ("lead_defaults.merge", "true", "unknown key"),
            ("context_window", "9999", "at least 10000"),
            ("context_windows.claude-opus-4-6", "9999", "at least 10000"),
            ("context_windows.", "300000", "unknown key"),
            ("context_windows", "300000", "unknown key"),
            ("default_context_limit", "lots", "a whole number"),
            ("shepherd.context_limit", "-1", "a whole number"),
            ("lead_defaults.review_rounds", "0", "nonzero"),
            (
                "lead_defaults.review_rounds",
                "2.5",
                "a whole number of rounds",
            ),
            (
                "view.theme",
                "solarized",
                "phosphor, purple-orange, catppuccin, herdr",
            ),
        ] {
            let err = format!("{:#}", set(&path, key, value).unwrap_err());
            assert!(err.contains(says), "{key} {value}: {err}");
        }
        assert!(format!("{:#}", unset(&path, "window").unwrap_err()).contains("unknown key"));
        assert!(format!("{:#}", get(&path, "window").unwrap_err()).contains("unknown key"));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn view_theme_round_trips_through_set_get_and_unset() {
        let (_dir, path) = config_with("context_window = 1000000\n");
        set(&path, "view.theme", "catppuccin").unwrap();
        assert_eq!(
            get(&path, "view.theme").unwrap().as_deref(),
            Some("catppuccin")
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "context_window = 1000000\n\n[view]\ntheme = \"catppuccin\"\n"
        );
        assert_eq!(view_theme(&path), (Palette::Catppuccin, None));
        assert!(unset(&path, "view.theme").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "context_window = 1000000\n"
        );
    }

    #[test]
    fn a_models_own_window_round_trips_through_set_get_and_unset() {
        let (_dir, path) = config_with("context_window = 1000000\n");
        let key = "context_windows.claude-opus-4-6";
        assert_eq!(get(&path, key).unwrap(), None);
        set(&path, key, "1M").unwrap();
        assert_eq!(get(&path, key).unwrap().as_deref(), Some("1000000"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "context_window = 1000000\n\n[context_windows]\nclaude-opus-4-6 = 1000000\n"
        );
        assert!(unset(&path, key).unwrap());
        assert!(!unset(&path, key).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "context_window = 1000000\n"
        );
    }

    #[test]
    fn a_models_own_window_under_the_minimum_fails_the_read_naming_it() {
        let (_dir, path) = config_with("[context_windows]\nclaude-opus-4-6 = 9999\n");
        let err = format!("{:#}", read(&path).unwrap_err());
        assert!(
            err.contains("context_windows.claude-opus-4-6 must be at least 10000"),
            "{err}"
        );
    }

    #[test]
    fn view_layout_round_trips_through_set_get_and_unset_and_is_side_by_side_unless_set() {
        let (_dir, path) = config_with("context_window = 1000000\n");
        assert_eq!(view_layout(&path), (Layout::SideBySide, None));
        assert_eq!(get(&path, "view.layout").unwrap(), None);

        set(&path, "view.layout", " stacked ").unwrap();

        assert_eq!(
            get(&path, "view.layout").unwrap().as_deref(),
            Some("stacked")
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "context_window = 1000000\n\n[view]\nlayout = \"stacked\"\n"
        );
        assert_eq!(view_layout(&path), (Layout::Stacked, None));
        set(&path, "view.layout", "side-by-side").unwrap();
        assert_eq!(view_layout(&path), (Layout::SideBySide, None));
        assert!(unset(&path, "view.layout").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "context_window = 1000000\n"
        );
    }

    #[test]
    fn a_view_layout_other_than_the_two_is_refused_and_changes_nothing() {
        let text = "[view]\nlayout = \"stacked\"\n";
        let (_dir, path) = config_with(text);
        for given in ["sideways", "", "Stacked", "side_by_side"] {
            let err = format!("{:#}", set(&path, "view.layout", given).unwrap_err());
            assert!(err.contains("side-by-side, stacked"), "{given:?}: {err}");
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn a_malformed_view_layout_warns_and_falls_back_to_side_by_side() {
        for (text, says) in [
            (
                "[view]\nlayout = \"diagonal\"\n",
                "view.layout: unknown layout \"diagonal\"",
            ),
            ("[view]\nlayout = 3\n", "layout"),
        ] {
            let (_dir, path) = config_with(text);
            let (layout, warning) = view_layout(&path);
            assert_eq!(layout, Layout::SideBySide, "{text}");
            let warning = warning.unwrap();
            assert!(warning.contains(says), "{text}: {warning}");
        }
    }

    #[test]
    fn token_values_take_k_and_m_suffixes_decimals_and_separators() {
        let (_dir, path) = config_with("");
        for (given, read) in [
            ("250000", "250000"),
            ("250k", "250000"),
            ("250K", "250000"),
            ("1M", "1000000"),
            ("1m", "1000000"),
            ("1.5M", "1500000"),
            ("12.5k", "12500"),
            ("1_000_000", "1000000"),
            ("1,000,000", "1000000"),
            (" 2,500k ", "2500000"),
            ("9223372036854775807", "9223372036854775807"),
        ] {
            set(&path, "context_window", given).unwrap();
            assert_eq!(
                get(&path, "context_window").unwrap().as_deref(),
                Some(read),
                "{given}"
            );
        }
    }

    #[test]
    fn a_token_value_in_another_form_is_refused_naming_the_accepted_forms() {
        let text = "context_window = 1000000\n";
        let (_dir, path) = config_with(text);
        for given in [
            "",
            "k",
            "lots",
            "250kk",
            "250g",
            "1.5",
            "1.2345k",
            "-1k",
            "1.k",
            ".5M",
            "25 0k",
            "999999999999999999999999999999999999999M",
            "1,5M",
            "25_0k",
            "1,0000",
            "1.5_0M",
            ",250k",
        ] {
            let err = format!("{:#}", set(&path, "context_window", given).unwrap_err());
            assert!(
                err.contains("250000, 250k, 1.5M or 1_000_000"),
                "{given:?}: {err}"
            );
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn a_limit_may_be_a_percentage_of_the_window_but_the_window_may_not() {
        let (_dir, path) = config_with("");
        set(&path, "default_context_limit", "65%").unwrap();
        set(&path, "shepherd.context_limit", " 50 % ").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "default_context_limit = \"65%\"\n\n[shepherd]\ncontext_limit = \"50%\"\n"
        );
        assert_eq!(
            get(&path, "default_context_limit").unwrap().as_deref(),
            Some("65%")
        );
        for (key, given, says) in [
            ("context_window", "65%", "250000, 250k"),
            ("default_context_limit", "0%", "between 1% and 100%"),
            ("default_context_limit", "101%", "between 1% and 100%"),
            ("default_context_limit", "6.5%", "a whole percentage"),
        ] {
            let err = format!("{:#}", set(&path, key, given).unwrap_err());
            assert!(err.contains(says), "{key} {given}: {err}");
        }
    }

    #[test]
    fn the_herdr_view_theme_is_kept_as_herdr() {
        let (_dir, path) = config_with("");
        set(&path, "view.theme", "herdr").unwrap();
        assert_eq!(get(&path, "view.theme").unwrap().as_deref(), Some("herdr"));
        assert_eq!(view_theme(&path), (Palette::Herdr, None));
        assert!(unset(&path, "view.theme").unwrap());
    }

    #[test]
    fn view_theme_is_phosphor_when_unset() {
        let (_dir, path) = config_with("");
        assert_eq!(view_theme(&path), (Palette::Phosphor, None));
    }

    #[test]
    fn an_unknown_view_theme_warns_and_falls_back_to_phosphor() {
        let (_dir, path) = config_with("[view]\ntheme = \"solarized\"\n");
        let (palette, warning) = view_theme(&path);
        assert_eq!(palette, Palette::Phosphor);
        let warning = warning.unwrap();
        assert!(warning.contains("unknown theme \"solarized\""), "{warning}");
        assert!(warning.contains("purple-orange"), "{warning}");
    }

    #[test]
    fn an_unreadable_config_warns_and_the_view_theme_falls_back_to_phosphor() {
        let (_dir, path) = config_with("view = 3\n");
        let (palette, warning) = view_theme(&path);
        assert_eq!(palette, Palette::Phosphor);
        assert!(warning.unwrap().contains(&path.display().to_string()));
    }
}

#[cfg(test)]
mod authority_tests {
    use super::*;

    fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        (dir, path)
    }

    #[test]
    fn a_joined_machine_names_its_authority_url_and_listens_nowhere() {
        let (_dir, config) = file("authority = \"https://desktop.lan:7443\"\n");
        assert_eq!(
            joined_authority(&config).unwrap().as_deref(),
            Some("https://desktop.lan:7443")
        );
        assert_eq!(authority_listen(&config).unwrap(), vec![]);
    }

    #[test]
    fn a_serving_machine_listens_and_is_joined_to_nothing() {
        let (_dir, config) = file("[authority]\nlisten = [\"0.0.0.0:7443\"]\n");
        assert_eq!(joined_authority(&config).unwrap(), None);
        assert_eq!(authority_listen(&config).unwrap().len(), 1);
    }

    #[test]
    fn embedded_is_joined_to_nothing() {
        let (_dir, config) = file("authority = \"embedded\"\n");
        assert_eq!(joined_authority(&config).unwrap(), None);
    }

    #[test]
    fn an_authority_that_is_neither_embedded_nor_https_is_refused() {
        let (_dir, config) = file("authority = \"http://desktop.lan:7443\"\n");
        assert!(read(&config).is_err());
    }

    #[test]
    fn joining_writes_the_url_and_keeps_the_rest() {
        let (_dir, config) = file("# mine\n\n[view]\ntheme = \"dark\"\n");
        set_joined_authority(&config, "https://desktop.lan:7443").unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "# mine\nauthority = \"https://desktop.lan:7443\"\n\n[view]\ntheme = \"dark\"\n"
        );
        set_joined_authority(&config, "https://other.lan:7443").unwrap();
        assert_eq!(
            joined_authority(&config).unwrap().as_deref(),
            Some("https://other.lan:7443")
        );
    }

    #[test]
    fn a_hosting_machine_names_its_remote_authority_and_is_joined_to_nothing() {
        let (_dir, config) = file("[authority]\nurl = \"https://cloud.example:443\"\n");
        assert_eq!(
            hosted_authority(&config).unwrap().as_deref(),
            Some("https://cloud.example:443")
        );
        assert_eq!(joined_authority(&config).unwrap(), None);
        assert_eq!(authority_listen(&config).unwrap(), vec![]);
    }

    #[test]
    fn an_authority_table_that_both_listens_and_names_a_url_or_names_one_not_https_is_refused() {
        for text in [
            "[authority]\nurl = \"https://cloud.example:443\"\nlisten = [\"0.0.0.0:7443\"]\n",
            "[authority]\nurl = \"http://cloud.example:443\"\n",
        ] {
            let (_dir, config) = file(text);
            assert!(read(&config).is_err(), "{text}");
        }
    }

    #[test]
    fn hosting_replaces_a_join_with_the_table_and_is_refused_on_a_machine_that_serves() {
        let (_dir, config) =
            file("authority = \"https://desktop.lan:7443\"\n\n[view]\ntheme = \"dark\"\n");
        set_hosted_authority(&config, "https://cloud.example:443").unwrap();
        assert_eq!(
            hosted_authority(&config).unwrap().as_deref(),
            Some("https://cloud.example:443")
        );
        assert_eq!(joined_authority(&config).unwrap(), None);
        assert!(
            fs::read_to_string(&config)
                .unwrap()
                .contains("theme = \"dark\"")
        );

        let text = "[authority]\nlisten = [\"0.0.0.0:7443\"]\n";
        let (_dir, serving) = file(text);
        assert!(set_hosted_authority(&serving, "https://cloud.example:443").is_err());
        assert_eq!(fs::read_to_string(&serving).unwrap(), text);
    }

    #[test]
    fn setting_the_host_writes_it_and_keeps_the_rest() {
        let (_dir, config) = file("# mine\n\n[view]\ntheme = \"dark\"\n");
        set_host(&config, "laptop-2").unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "# mine\nhost = \"laptop-2\"\n\n[view]\ntheme = \"dark\"\n"
        );
        set_host(&config, "laptop-3").unwrap();
        assert_eq!(read(&config).unwrap().host.as_deref(), Some("laptop-3"));
    }

    #[test]
    fn a_host_names_each_herds_repo_and_gh_account_there() {
        let (_dir, config) = file(
            "host = \"laptop-2\"\n\n[repos]\nalpha = \"~/src/alpha\"\n\n[gh_accounts]\nalpha = \"me-work\"\n",
        );
        let file = read(&config).unwrap();
        assert_eq!(file.repos["alpha"], "~/src/alpha");
        assert_eq!(file.gh_accounts["alpha"], "me-work");
    }

    #[test]
    fn a_hosts_max_for_a_herd_must_be_at_least_1() {
        let (_dir, config) = file("[max]\nalpha = 3\nbeta = 0\n");
        let err = format!("{:#}", read(&config).unwrap_err());
        assert!(err.ends_with("max.beta must be at least 1, got 0"), "{err}");
    }

    #[test]
    fn joining_is_refused_on_a_machine_that_serves() {
        let text = "[authority]\nlisten = [\"0.0.0.0:7443\"]\n";
        let (_dir, config) = file(text);
        assert!(set_joined_authority(&config, "https://desktop.lan:7443").is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), text);
    }

    #[test]
    fn shared_lists_each_herd_with_when_it_was_shared_or_true_for_all_of_it() {
        let (_dir, config) = file(
            "authority = \"https://cloud.example\"\n[shared]\nalpha = \"2026-12-27T10:00:00Z\"\n\
             beta = true\ngamma = 2026-12-27T12:00:00+02:00\n",
        );
        let at = humantime::parse_rfc3339("2026-12-27T10:00:00Z").unwrap();
        assert_eq!(
            shares(&config).unwrap(),
            BTreeMap::from([
                ("alpha".to_string(), Share::Since(at)),
                ("beta".to_string(), Share::Whole),
                ("gamma".to_string(), Share::Since(at)),
            ])
        );
        let (_dir, none) = file("authority = \"https://cloud.example\"\n");
        assert_eq!(shares(&none).unwrap(), BTreeMap::new());
    }

    #[test]
    fn a_share_that_is_neither_a_time_nor_true_is_refused_naming_its_herd() {
        for value in [
            "false",
            "\"yesterday\"",
            "3",
            "\"2026-12-27\"",
            "2026-12-27T10:00:00",
        ] {
            let (_dir, config) = file(&format!("[shared]\nalpha = {value}\n"));
            let err = format!("{:#}", shares(&config).unwrap_err());
            assert!(
                err.contains("alpha") && err.contains("an RFC 3339 time or true"),
                "{value}: {err}"
            );
        }
    }

    #[test]
    fn sharing_a_herd_adds_it_and_taking_it_off_leaves_the_rest() {
        let (_dir, config) =
            file("authority = \"https://cloud.example\"\n\n[shared]\nbeta = true # mine\n");
        let at = humantime::parse_rfc3339("2026-12-27T10:00:00Z").unwrap();

        set_share(&config, "alpha", Share::Since(at)).unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "authority = \"https://cloud.example\"\n\n[shared]\nbeta = true # mine\nalpha = \"2026-12-27T10:00:00Z\"\n"
        );
        rename_share(&config, "alpha", "gamma").unwrap();
        assert_eq!(shares(&config).unwrap()["gamma"], Share::Since(at));
        assert!(remove_share(&config, "gamma").unwrap());
        assert!(!remove_share(&config, "gamma").unwrap());
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "authority = \"https://cloud.example\"\n\n[shared]\nbeta = true # mine\n"
        );
    }

    #[test]
    fn a_first_share_writes_its_table() {
        let (_dir, config) = file("authority = \"https://cloud.example\"\n");
        set_share(&config, "alpha", Share::Whole).unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "authority = \"https://cloud.example\"\n\n[shared]\nalpha = true\n"
        );
    }

    #[test]
    fn a_list_written_for_serve_shares_nothing_on_an_authority_joined_since() {
        let served = "shared_on = \"serve\"\n\n[shared]\nalpha = true\n";
        let (_dir, config) = file(served);
        assert!(matches!(serve_list(&config).unwrap(), ServeList::Has(s) if s.len() == 1));
        let left = set_joined_authority(&config, "https://cloud.example").unwrap();
        assert_eq!(left, ["alpha"]);
        assert!(shares(&config).unwrap().is_empty());
        assert_eq!(serve_list(&config).unwrap(), ServeList::Left);

        // As edited by hand, which leaves the list.
        let (_dir, config) = file(&format!("authority = \"https://cloud.example\"\n{served}"));
        assert!(shares(&config).unwrap().is_empty());
        assert_eq!(publishing_authority(&config).unwrap(), None);
        set_share(&config, "beta", Share::Whole).unwrap();
        let shared = shares(&config).unwrap();
        assert_eq!(shared.into_keys().collect::<Vec<_>>(), ["beta"]);
    }

    #[test]
    fn joining_another_authority_empties_shared_and_names_its_herds() {
        let (_dir, config) =
            file("authority = \"https://cloud.example\"\n\n[shared]\nalpha = true\nbeta = true\n");
        assert_eq!(
            set_joined_authority(&config, "https://cloud.example").unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(shares(&config).unwrap().len(), 2);
        assert_eq!(
            set_joined_authority(&config, "https://other.example").unwrap(),
            ["alpha", "beta"]
        );
        assert_eq!(shares(&config).unwrap(), BTreeMap::new());
    }

    #[test]
    fn an_authority_with_no_port_is_the_one_with_443() {
        for text in [
            "authority = \"https://cloud.example\"\n\n[shared]\nalpha = true\n",
            "authority = \"https://cloud.example:443\"\n\n[shared]\nalpha = true\n",
        ] {
            let (_dir, config) = file(text);
            assert_eq!(
                joined_authority(&config).unwrap().as_deref(),
                Some("https://cloud.example:443")
            );
            for url in ["https://cloud.example", "https://cloud.example:443"] {
                let unshared = set_joined_authority(&config, url).unwrap();
                assert_eq!(unshared, Vec::<String>::new(), "{url}: {text}");
            }
            assert_eq!(shares(&config).unwrap().len(), 1);
        }
        for url in ["https://cloud.example", "https://cloud.example:443"] {
            let text = format!("[authority]\nurl = \"{url}\"\n");
            let (_dir, config) = file(&text);
            assert_eq!(
                hosted_authority(&config).unwrap().as_deref(),
                Some("https://cloud.example:443")
            );
            set_joined_authority(&config, "https://cloud.example:443").unwrap();
            assert_eq!(fs::read_to_string(&config).unwrap(), text);
            convert_hosted_authority(&config, "https://cloud.example:443", &[]).unwrap();
            assert!(joined_authority(&config).unwrap().is_some());
        }
    }

    #[test]
    fn an_authority_is_the_same_in_every_spelling_of_its_host() {
        let url = "https://cloud.example:443";
        for written in ["https://Cloud.Example:443", "https://cloud.example."] {
            let (_dir, config) = file(&format!(
                "authority = \"{written}\"\nshared_on = \"{written}\"\n\n[shared]\nalpha = true\n"
            ));
            assert_eq!(joined_authority(&config).unwrap().as_deref(), Some(url));
            assert_eq!(shares(&config).unwrap().len(), 1, "{written}");

            let unshared = set_joined_authority(&config, url).unwrap();

            assert_eq!(unshared, Vec::<String>::new(), "{written}");
            assert_eq!(shares(&config).unwrap().len(), 1, "{written}");
            let text = fs::read_to_string(&config).unwrap();
            assert!(text.contains(&format!("authority = \"{url}\"")), "{text}");
            // An earlier loopherd compares the two as text.
            assert!(text.contains(&format!("shared_on = \"{url}\"")), "{text}");

            let (_dir, config) = file(&format!("[authority]\nurl = \"{written}\"\n"));
            assert_eq!(hosted_authority(&config).unwrap().as_deref(), Some(url));
        }
    }

    #[test]
    fn shared_on_is_spelled_as_the_authority_beside_it() {
        let written = "https://Cloud.Example:443";
        let (_dir, config) = file(&format!(
            "authority = \"{written}\"\nshared_on = \"serve\"\n\n[shared]\nbeta = true\n"
        ));
        set_share(&config, "alpha", Share::Whole).unwrap();
        let text = fs::read_to_string(&config).unwrap();
        assert!(
            text.contains(&format!("shared_on = \"{written}\"")),
            "{text}"
        );

        let (_dir, config) = file(&format!(
            "shared_on = \"{written}\"\n\n[shared]\nbeta = true\n\n[authority]\nurl = \"{written}\"\n"
        ));
        let url = "https://cloud.example:443";
        convert_hosted_authority(&config, url, &["alpha".into()]).unwrap();
        let text = fs::read_to_string(&config).unwrap();
        assert!(text.contains(&format!("shared_on = \"{url}\"")), "{text}");
        assert_eq!(shares(&config).unwrap().len(), 2, "{text}");
    }

    #[test]
    fn joining_the_url_a_table_hosts_on_keeps_the_table_and_another_url_replaces_it() {
        let text = "[authority]\nurl = \"https://cloud.example\"\n\n[view]\ntheme = \"dark\"\n";
        let (_dir, config) = file(text);
        set_joined_authority(&config, "https://cloud.example").unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), text);
        set_joined_authority(&config, "https://other.example").unwrap();
        assert_eq!(
            joined_authority(&config).unwrap().as_deref(),
            Some("https://other.example:443")
        );
        assert_eq!(
            read(&config).unwrap().view.unwrap().theme.as_deref(),
            Some("dark")
        );
    }

    #[test]
    fn set_follow_adds_and_drops_herds_and_keeps_the_rest_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        for (before, herds, after) in [
            (
                "[shared]\na = true\n",
                &["b"][..],
                "follow = [\"b\"]\n[shared]\na = true\n",
            ),
            (
                "shared_on = \"serve\"\n\n[shared]\na = true\n",
                &["b"],
                "shared_on = \"serve\"\nfollow = [\"b\"]\n\n[shared]\na = true\n",
            ),
            (
                "follow = [\"z\", \"b\"] # mine\n",
                &["a", "b"],
                "follow = [\"b\", \"a\"] # mine\n",
            ),
            ("follow = [\"z\"]\n", &[], "follow = []\n"),
            (
                "follow = [\n  \"z\", # work\n  \"b\", # home\n]\n",
                &["b", "z"],
                "follow = [\n  \"z\", # work\n  \"b\", # home\n]\n",
            ),
        ] {
            std::fs::write(&config, before).unwrap();
            let herds = herds.iter().map(|herd| herd.to_string()).collect();
            set_follow(&config, &herds).unwrap();
            assert_eq!(std::fs::read_to_string(&config).unwrap(), after);
        }
    }

    #[test]
    fn converting_a_hosting_table_joins_shares_what_was_published_and_follows_nothing() {
        let (_dir, config) = file(
            "# mine\n[authority]\nurl = \"https://cloud.example\"\n\n[view]\ntheme = \"dark\"\n",
        );

        convert_hosted_authority(
            &config,
            "https://cloud.example",
            &["alpha".into(), "beta".into()],
        )
        .unwrap();

        let read = read(&config).unwrap();
        assert!(
            matches!(&read.authority, Some(AuthoritySetting::Joined(url)) if url == "https://cloud.example:443")
        );
        assert_eq!(read.follow, Some(BTreeSet::new()));
        assert_eq!(
            read.shared,
            BTreeMap::from([
                ("alpha".into(), Share::Whole),
                ("beta".into(), Share::Whole)
            ])
        );
        assert_eq!(read.view.unwrap().theme.as_deref(), Some("dark"));
        assert!(fs::read_to_string(&config).unwrap().contains("# mine"));
    }

    #[test]
    fn a_table_naming_another_url_by_now_isnt_converted() {
        let text = "[authority]\nurl = \"https://other.example\"\n";
        let (_dir, config) = file(text);
        convert_hosted_authority(&config, "https://cloud.example", &[]).unwrap_err();
        assert_eq!(fs::read_to_string(&config).unwrap(), text);
    }

    #[test]
    fn converting_a_hosting_table_keeps_every_comment_beside_and_inside_it() {
        let (_dir, config) = file(
            "# mine\n[authority] # the cloud\n# moved in May\nurl = \"https://cloud.example\" # ours\n\
             # listen = []\n\n# dark\n[view]\ntheme = \"dark\"\n",
        );

        convert_hosted_authority(&config, "https://cloud.example", &["alpha".into()]).unwrap();

        let text = fs::read_to_string(&config).unwrap();
        assert!(
            text.starts_with(
                "# mine\n# the cloud\n# moved in May\n\
                 authority = \"https://cloud.example\" # ours\n"
            ),
            "{text}"
        );
        for comment in ["# listen = []\n", "\n# dark\n[view]\n"] {
            assert_eq!(text.matches(comment).count(), 1, "{comment:?}: {text}");
        }
        assert_eq!(read(&config).unwrap().shared.len(), 1);
    }

    #[test]
    fn converting_an_inline_hosting_table_keeps_the_comment_beside_it() {
        let (_dir, config) =
            file("# mine\nauthority = { url = \"https://cloud.example\" } # ours\n");

        convert_hosted_authority(&config, "https://cloud.example", &[]).unwrap();

        let text = fs::read_to_string(&config).unwrap();
        assert!(
            text.starts_with("# mine\nauthority = \"https://cloud.example\" # ours\n"),
            "{text}"
        );
    }
}
