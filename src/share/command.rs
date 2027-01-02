//! `loopherd herd share <herd>`: publish one herd of this machine's to the
//! authority it joined, while the herd runs (D508 items 6, 7, 12 and 15).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use super::{Left, Sharing};
use crate::authority::Authority;
use crate::config::Share;
use crate::herd_log::HerdLog;
use crate::herdr::Agent;
use crate::host_loop::mirror::Mirror;
use crate::host_loop::requests;
use crate::joined::Place;
use crate::serve::{RemotePeople, Role};

/// The largest event body a cloud authority takes, in bytes of JSON (D458).
const LARGEST_EVENT: usize = 65_536;

/// How many tries in a row may fail before the first publish gives up.
const TRIES: u32 = 8;

/// Where a herd is shared from and to.
pub struct Ground<'a> {
    pub sharing: &'a Sharing,
    /// The authority's log.
    pub log: &'a dyn HerdLog,
    /// This machine's own stores.
    pub authority: &'a dyn Authority,
    pub place: &'a Place,
    pub home: &'a Path,
    /// Where `loopherd host` keeps its place in each shared herd's requests.
    pub places: &'a Path,
    /// Who is on the account, as the authority says now.
    pub people: &'a dyn Fn() -> Result<RemotePeople>,
    /// herdr's agents, when it answers.
    pub agents: Option<&'a [Agent]>,
}

impl<'a> Ground<'a> {
    fn mirror(&self) -> Mirror<'a> {
        let device = requests::Writer::Device(self.sharing.device.clone());
        Mirror::new(self.authority, self.log, self.home, device).sharing(Some(self.sharing.clone()))
    }

    fn config(&self) -> PathBuf {
        self.sharing.config_dir.join("config.toml")
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct How {
    /// Share without asking.
    pub yes: bool,
    /// Print the events that would be sent, one JSON object a line, and send none.
    pub dry_run: bool,
    /// Whether there is a terminal to ask on.
    pub terminal: bool,
}

/// Shares `herd`: refuses, changing nothing, when it can't be shared; says
/// what goes up and asks; then lists it in `[shared]` and returns once its
/// log holds the herd whole. A herd listed already is only brought in step.
pub fn share(
    ground: &Ground,
    herd: &str,
    how: How,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<()> {
    let sharing = ground.sharing;
    let url = &sharing.url;
    if !ground.place.defines(herd) {
        bail!(
            "refused: no herd file here defines {herd}; only the machine with its herd file \
             shares a herd"
        );
    }
    if ground.place.follows(herd) {
        bail!(
            "refused: this machine follows a herd {herd} on {url}, which another device \
             publishes; rename the one here first (`loopherd herd rename {herd} <name>`)"
        );
    }
    let listed = sharing.now()?.get(herd).copied();
    refuse_followed_members(ground)?;
    super::refuse_without_host(sharing)?;
    let people = readers(ground)?;
    let mirror = ground.mirror();
    let listing = (ground.log.listing()).map_err(|e| anyhow!("ask {url} for its herds: {e}"))?;
    let reading = || format!("read {herd}'s log on {url}");
    // Asked about by name only once it is listed: nobody has agreed to share it yet.
    let folded = match listing.herds.iter().any(|listed| listed == herd) {
        true => mirror.folded(herd).with_context(reading)?.0,
        false => Value::Null,
    };
    let publisher = (mirror.published_elsewhere(herd, &folded)).with_context(reading)?;
    if let Some(publisher) = publisher {
        bail!(
            "refused: {publisher} publishes a herd {herd} on {url} already; rename the one here \
             first (`loopherd herd rename {herd} <name>`)"
        );
    }
    let share = listed.unwrap_or_else(|| Share::Since(SystemTime::now()));
    let (events, observed, left) = mirror.first_events(herd, share, &folded, ground.agents)?;
    if !listing.self_hosted {
        refuse_oversized(herd, url, &events)?;
    }
    if how.dry_run {
        for event in &events {
            writeln!(out, "{event}")?;
        }
        return Ok(());
    }
    if listed.is_some() {
        if events.is_empty() {
            writeln!(
                out,
                "{herd} is shared on {url} already, and up to date there"
            )?;
            return Ok(());
        }
        writeln!(
            out,
            "{herd} is listed in [shared] already; sending what {url} lacks of it"
        )?;
    } else {
        say_what_goes_up(herd, url, people, &observed, left, out)?;
        agree(herd, how, input, out)?;
    }

    let _held = sharing.publishing()?;
    // Read again, as it may have been listed or taken off while this asked.
    let relisted = sharing.now()?.get(herd).copied();
    let share = match relisted {
        Some(share) => share,
        None => list(ground, herd)?,
    };
    if let Err(e) = mirror.publish(herd, share, ground.agents, TRIES) {
        if mirror.sent() > 0 || relisted.is_some() {
            return Err(e.context(format!(
                "{herd} is listed in [shared], but not all of it went up; `loopherd host` goes \
                 on sending the rest, and running this again waits for it"
            )));
        }
        crate::config::remove_share(&ground.config(), herd).with_context(|| {
            format!("take {herd} off [shared] again, as `loopherd host` would publish it")
        })?;
        requests::forget_place(ground.places, herd)?;
        return Err(e.context(format!(
            "{herd} stays private: nothing of it went up to {url}"
        )));
    }
    writeln!(
        out,
        "shared {herd} on {url}; `loopherd host` keeps it up to date there"
    )?;
    Ok(())
}

/// Fails unless the human agrees to share `herd`, or did with `--yes`.
fn agree(herd: &str, how: How, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    if how.yes {
        return Ok(());
    }
    if !how.terminal {
        bail!(
            "refused: there is no terminal to ask on; run it with --yes once you agree \
             to what it says goes up"
        );
    }
    write!(out, "Share {herd}? [y/N] ")?;
    out.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer).context("read the answer")?;
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => bail!("not shared; nothing was changed"),
    }
}

/// Where a herd is shared on the `serve` its own machine runs.
pub struct OwnServe<'a> {
    pub config: PathBuf,
    /// What `serve` shows this machine's own commands of its log.
    pub log: &'a dyn HerdLog,
    /// This machine's own stores.
    pub authority: &'a dyn Authority,
    pub home: &'a Path,
    /// Who is on the account, as `serve` says now.
    pub people: &'a dyn Fn() -> Result<RemotePeople>,
}

/// How long the running `serve` may take to publish a herd once it is listed.
const SERVE_PUBLISHES: Duration = Duration::from_secs(30);

/// Shares `herd` on this machine's own running `serve`: refuses, changing
/// nothing, when it can't be shared; says what goes up and asks; then lists it
/// in `[shared]` and returns once `serve`, which publishes it, shows it whole.
pub fn share_on_serve(
    ground: &OwnServe,
    herd: &str,
    how: How,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<()> {
    const ON: &str = "this machine's `loopherd authority serve`";
    if !(crate::herd::is_name(herd) && ground.authority.herds().defines(herd)?) {
        bail!("refused: no herd file here defines {herd}");
    }
    let listing = (ground.log.listing()).map_err(|e| anyhow!("ask {ON} for its herds: {e}"))?;
    if let Some(device) = listing.published_by.get(herd) {
        bail!(
            "refused: {device} publishes a herd {herd} on {ON} already; rename the one here \
             first (`loopherd herd rename {herd} <name>`)"
        );
    }
    let twin = |other: &&String| *other != herd && other.eq_ignore_ascii_case(herd);
    if let Some(twin) = listing.herds.iter().find(twin) {
        bail!(
            "refused: {ON} holds a herd {twin}, whose name differs only in case; rename the one \
             here first (`loopherd herd rename {herd} <name>`)"
        );
    }
    // Only tells what goes up: `serve` itself publishes it.
    let mirror = Mirror::new(
        ground.authority,
        ground.log,
        ground.home,
        requests::Writer::Authority,
    );
    let listed = crate::config::shares(&ground.config)?.remove(herd);
    let share = listed.unwrap_or_else(|| Share::Since(SystemTime::now()));
    let lacks = |share: Share| {
        let (folded, _) = mirror.folded(herd)?;
        mirror.first_events(herd, share, &folded, None)
    };
    let (events, observed, left) = lacks(share)?;
    if how.dry_run {
        for event in &events {
            writeln!(out, "{event}")?;
        }
        return Ok(());
    }
    match listed {
        Some(_) if events.is_empty() => {
            writeln!(
                out,
                "{herd} is shared on {ON} already, and up to date there"
            )?;
            return Ok(());
        }
        Some(_) => writeln!(out, "{herd} is listed in [shared] already")?,
        None => {
            let people = (ground.people)().context("read who is on the account")?;
            let here = people.people.iter().filter(|p| p.removed_at.is_none());
            say_what_goes_up(herd, ON, here.count(), &observed, left, out)?;
            agree(herd, how, input, out)?;
            crate::config::set_share(&ground.config, herd, share)?;
        }
    }
    let asked = Instant::now();
    loop {
        // As listed, since the file keeps whole seconds.
        let share = crate::config::shares(&ground.config)?.remove(herd);
        let share = share.with_context(|| format!("{herd} was taken off [shared] meanwhile"))?;
        if lacks(share)?.0.is_empty() {
            break;
        }
        if asked.elapsed() > SERVE_PUBLISHES {
            bail!(
                "{herd} is listed in [shared], but {ON} hasn't published all of it yet; what it \
                 prints says why, and running this again waits for it"
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    writeln!(
        out,
        "shared {herd} on {ON}, which keeps it up to date there"
    )?;
    Ok(())
}

/// `$STATE/authority/renaming.json`: the rename of a shared herd begun here
/// whose publishing isn't done, which alone tells that `new` is the herd
/// agreed to be shared as `old`, and not one of this machine's private ones.
#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
struct Renaming {
    old: String,
    new: String,
    /// The authority it was shared on.
    url: String,
}

impl Renaming {
    fn file(state: &Path) -> PathBuf {
        state.join("authority").join("renaming.json")
    }

    fn read(state: &Path) -> Option<Renaming> {
        let text = std::fs::read_to_string(Renaming::file(state)).ok()?;
        serde_json::from_str(&text).ok()
    }
}

/// Forgets the rename begun that names `herd`, which is another herd's name
/// from now on, or nobody's.
pub fn forget_renaming(state: &Path, herd: &str) -> Result<()> {
    match Renaming::read(state).is_some_and(|begun| begun.old == herd || begun.new == herd) {
        true => {
            let file = Renaming::file(state);
            std::fs::remove_file(&file).with_context(|| format!("remove {}", file.display()))
        }
        false => Ok(()),
    }
}

/// A shared herd being removed or renamed here, whose log follows. Holds off
/// `loopherd host`'s writes meanwhile.
pub struct Moving<'a> {
    ground: &'a Ground<'a>,
    herd: &'a str,
    mirror: Mirror<'a>,
    _held: crate::lock::Lock,
}

impl<'a> Moving<'a> {
    /// Fails, before anything changes here, when `herd`'s log can't be read.
    pub fn begin(ground: &'a Ground, herd: &'a str) -> Result<Moving<'a>> {
        let url = &ground.sharing.url;
        ground.sharing.now()?;
        let mirror = ground.mirror();
        mirror.folded(herd).with_context(|| {
            format!(
                "nothing was changed: {herd} is shared on {url}, which has to be told; try again \
                 once it can be reached"
            )
        })?;
        Ok(Moving {
            ground,
            herd,
            mirror,
            _held: ground.sharing.publishing()?,
        })
    }

    fn renaming(&self, new: &str) -> Renaming {
        Renaming {
            old: self.herd.into(),
            new: new.into(),
            url: self.ground.sharing.url.clone(),
        }
    }

    /// Notes that the herd is about to become `new` here, for
    /// [`Moving::left_unpublished`] once that is interrupted.
    pub fn renames_to(&self, new: &str) -> Result<()> {
        let file = Renaming::file(&self.ground.sharing.state);
        crate::joined::write_replacing(&file, &serde_json::to_string(&self.renaming(new))?)
    }

    /// Whether a rename to `new` was begun here and finished but for its
    /// publishing. One interrupted sooner, or whose clean-up failed, is still
    /// [`crate::herd::rename`]'s to resume, even with nothing left under the
    /// herd's own name.
    pub fn left_unpublished(&self, new: &str) -> Result<bool> {
        let authority = self.ground.authority;
        let begun = Renaming::read(&self.ground.sharing.state);
        let has_runs = |r: &crate::ledger::AgentRecord| r.herd.as_deref() == Some(self.herd);
        Ok(begun == Some(self.renaming(new))
            && authority.herds().unfinished_rename(self.herd)?.is_none()
            && authority.herds().stored(self.herd)?.is_none()
            && authority.herds().stored(new)?.is_some()
            && !authority.ledger().entries()?.values().any(has_runs))
    }

    /// Fails when another device publishes `new`.
    pub fn refuse_taken(&self, new: &str) -> Result<()> {
        let url = &self.ground.sharing.url;
        let (folded, _) = self.mirror.folded(new)?;
        if let Some(publisher) = self.mirror.published_elsewhere(new, &folded)? {
            bail!(
                "refused: {publisher} publishes a herd {new} on {url} already; pick another name"
            );
        }
        Ok(())
    }

    /// Publishes that the herd, gone here, was removed, then takes it off
    /// `[shared]`; returns the line saying so.
    pub fn removed(&self) -> Result<String> {
        let (herd, url) = (self.herd, &self.ground.sharing.url);
        self.publish_removed(&format!(
            "run `loopherd herd remove {herd}` again to finish"
        ))?;
        crate::config::remove_share(&self.ground.config(), herd)?;
        forget_renaming(&self.ground.sharing.state, herd)?;
        Ok(format!(
            "published {herd}'s removal to {url} and took it off [shared]"
        ))
    }

    /// Lists the herd, renamed here, in `[shared]` as `new`, and publishes
    /// that the old name is gone; returns the line saying so.
    pub fn renamed(&self, new: &str) -> Result<String> {
        let (herd, url) = (self.herd, &self.ground.sharing.url);
        let finish = format!("run `loopherd herd rename {herd} {new}` again to finish");
        self.publish_removed(&finish)?;
        let share = self.ground.sharing.now()?.get(herd).copied();
        if let Some(share) = share {
            requests::start_from_now(self.ground.places, self.ground.log, new, share)
                .context(finish.clone())?;
            forget_what_was_known(self.ground.sharing, new).context(finish)?;
        }
        crate::config::rename_share(&self.ground.config(), herd, new)?;
        forget_renaming(&self.ground.sharing.state, herd)?;
        Ok(format!(
            "published {herd}'s removal to {url}; {new} is shared in its place, and `loopherd \
             host` publishes it"
        ))
    }

    fn publish_removed(&self, finish: &str) -> Result<()> {
        let (herd, url) = (self.herd, &self.ground.sharing.url);
        self.mirror.publish_removed(herd, TRIES).with_context(|| {
            format!("{herd} is gone here, but {url} wasn't told all of it; {finish}")
        })
    }
}

/// Has feed wait for `loopherd host` to read which names are granted in
/// `herd`: any known from when it was last shared may be out of date (D510).
fn forget_what_was_known(sharing: &Sharing, herd: &str) -> Result<()> {
    crate::grants::Grants::new(&sharing.state, &sharing.url).doubt(herd)
}

/// Lists `herd` in `[shared]` as of now, so that no request its log holds
/// already ever runs; returns the entry as written.
fn list(ground: &Ground, herd: &str) -> Result<Share> {
    let sharing = ground.sharing;
    let share = Share::Since(SystemTime::now());
    requests::start_from_now(ground.places, ground.log, herd, share)
        .with_context(|| format!("read where {herd}'s log ends; nothing went up"))?;
    forget_what_was_known(sharing, herd)?;
    let listed = crate::config::set_share(&ground.config(), herd, share);
    if let Err(e) = listed {
        requests::forget_place(ground.places, herd)?;
        return Err(e.context(format!("list {herd} in [shared]; nothing went up")));
    }
    let shares = sharing.now()?;
    shares
        .get(herd)
        .copied()
        .with_context(|| format!("{herd} was taken off [shared] meanwhile; nothing went up"))
}

/// Fails while this machine runs members of herds it follows, which nothing
/// would serve once it shares one (D508 item 12, until LH-2116).
fn refuse_followed_members(ground: &Ground) -> Result<()> {
    let entries = ground.authority.ledger().entries()?;
    let followed = (entries.values()).filter(|r| {
        let here = r
            .hosted_elsewhere(ground.authority.ledger().host())
            .is_none();
        !r.retired && here && !ground.place.is_own_member(r)
    });
    let names: Vec<&str> = followed.map(|r| r.name.as_str()).collect();
    if !names.is_empty() {
        bail!(
            "refused: this machine runs members of herds it follows, and can't yet share one \
             too: {}; retire them first (`loopherd retire --close <name>`)",
            names.join(", ")
        );
    }
    Ok(())
}

/// How many people will be able to read the herd; fails unless this
/// machine's person is an owner, as only an owner's device publishes.
fn readers(ground: &Ground) -> Result<usize> {
    let url = &ground.sharing.url;
    let listed = (ground.people)().with_context(|| format!("ask {url} who is on the account"))?;
    if let Some(unread) = listed.unread {
        bail!("can't tell who would read it: {unread}");
    }
    let here: Vec<_> = (listed.people.iter())
        .filter(|p| p.removed_at.is_none())
        .collect();
    let you = listed.you.as_deref();
    match you.and_then(|you| here.iter().find(|p| p.id == you)) {
        Some(person) if person.role == Role::Owner => Ok(here.len()),
        Some(person) => bail!(
            "refused: this machine is paired as {}'s, an operator's, and only an owner's device \
             publishes a herd; have an owner of {url} pair it as theirs, or make {} an owner",
            person.name,
            person.name
        ),
        None => bail!(
            "refused: {url} doesn't say whose device this machine is, and only an owner's \
             publishes a herd; have an owner pair it again"
        ),
    }
}

/// Fails naming each event the authority would refuse as too large, with
/// what makes it smaller.
fn refuse_oversized(herd: &str, url: &str, events: &[Value]) -> Result<()> {
    let mut over = vec![];
    for event in events {
        let bytes = event.to_string().len();
        if bytes <= LARGEST_EVENT {
            continue;
        }
        let member = event["member"].as_str().unwrap_or_default();
        let retire = format!("retire {member}, as a member retired before the share stays here");
        let (what, fix) = match event["kind"].as_str().unwrap_or_default() {
            "herd.defined" => (
                format!("{herd}'s herd file with its prompt files"),
                "shorten them".to_string(),
            ),
            "ledger.member_set" => (format!("{member}'s ledger record"), retire),
            "mailbox.appended" => (format!("an entry in {member}'s mailbox"), retire),
            "paused.set" => (
                format!("{herd}'s pause"),
                "pause it with a shorter reason".to_string(),
            ),
            kind => (format!("a {kind} event"), "make it smaller".to_string()),
        };
        over.push(format!("{what} takes {bytes} bytes: {fix}"));
    }
    if !over.is_empty() {
        bail!(
            "refused: {url} takes no event over {LARGEST_EVENT} bytes: {}",
            over.join("; ")
        );
    }
    Ok(())
}

fn say_what_goes_up(
    herd: &str,
    url: &str,
    people: usize,
    observed: &Value,
    left: Left,
    out: &mut dyn Write,
) -> Result<()> {
    let len = |value: &Value| match value {
        Value::Array(list) => list.len(),
        Value::Object(object) => object.len(),
        _ => 0,
    };
    let entries = (observed["mailboxes"].as_object().into_iter())
        .flat_map(|mailboxes| mailboxes.values())
        .map(len)
        .sum();
    let paused = match observed["paused"].is_null() {
        true => "not paused now",
        false => "paused now",
    };
    let readers = match people {
        1 => "the 1 person on the account".to_string(),
        n => format!("all {n} people on the account"),
    };
    writeln!(
        out,
        "Sharing {herd} sends to {url}, where {readers} can read it from any paired device:\n\
         \x20 the herd file and {}, in full\n\
         \x20 {}: whole prompts, parameters, launch arguments, branches, session IDs and full \
         local paths\n\
         \x20 {}, in full\n\
         \x20 pause reasons ({paused}), gate results ({} so far) and handoff times ({} so far)\n\
         From then on, what changes in the herd goes up too.",
        counted(
            len(&observed["herd"]["prompts"]),
            "prompt file",
            "prompt files"
        ),
        counted(len(&observed["ledger"]), "member", "members"),
        counted(entries, "mailbox entry", "mailbox entries"),
        len(&observed["gates"]),
        len(&observed["handoffs"]),
    )?;
    if left != Left::default() {
        writeln!(
            out,
            "What had ended before now stays here: {} of its members, {}, and its gate runs.",
            counted(left.runs, "run", "runs"),
            counted(left.entries, "mailbox entry", "mailbox entries"),
        )?;
    }
    writeln!(
        out,
        "Handoff files, pane contents, transcripts, config.toml, sandbox/ and credentials never \
         go up. Nothing is scanned for secrets or masked.\n\
         No command undoes this yet."
    )?;
    Ok(())
}

fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::authority::EmbeddedAuthority;
    use crate::herd_log::LogError;
    use crate::report::{Body, Entry};
    use crate::serve::Person;
    use crate::share::HostFile;
    use crate::test_fakes::RefusingLog;

    const URL: &str = "https://cloud.example:443";
    const CONFIG: &str = "authority = \"https://cloud.example:443\"\nhost = \"laptop\"\n";

    /// An owner's machine joined to `URL` as `laptop`, whose `loopherd host`
    /// runs, with private herds `alpha` and `beta`.
    struct Desk {
        dir: tempfile::TempDir,
        authority: EmbeddedAuthority,
        log: RefusingLog,
        host: Option<(crate::lock::Lock, HostFile)>,
        role: Role,
        self_hosted: bool,
        /// Each herd whose log was read by name.
        asked: Mutex<Vec<String>>,
    }

    /// `RefusingLog` as the authority of a machine's own `serve`, or a cloud one.
    struct Placed<'a>(&'a RefusingLog, bool, &'a Mutex<Vec<String>>);

    impl HerdLog for Placed<'_> {
        fn append(
            &self,
            herd: &str,
            write_id: &str,
            body: Value,
        ) -> Result<crate::herd_log::Appended, LogError> {
            self.0.append(herd, write_id, body)
        }
        fn read_after(
            &self,
            herd: &str,
            cursor: u64,
        ) -> Result<Vec<crate::herd_log::Event>, LogError> {
            self.2.lock().unwrap().push(herd.into());
            self.0.read_after(herd, cursor)
        }
        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.2.lock().unwrap().push(herd.into());
            self.0.snapshot(herd)
        }
        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.0.herds()
        }
        fn listing(&self) -> Result<crate::herd_log::Listing, LogError> {
            Ok(crate::herd_log::Listing {
                self_hosted: self.1,
                ..self.0.listing()?
            })
        }
        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.0.compact(herd, through)
        }
    }

    impl Desk {
        fn new() -> Desk {
            Desk::refused([])
        }

        /// One whose authority refuses its first writes with `refusals`.
        fn refused(refusals: impl IntoIterator<Item = LogError>) -> Desk {
            let dir = tempfile::tempdir().unwrap();
            let desk = Desk {
                authority: EmbeddedAuthority::at(dir.path()),
                log: RefusingLog::folding(crate::herd_state::fold, refusals),
                host: None,
                role: Role::Owner,
                self_hosted: false,
                asked: Mutex::default(),
                dir,
            };
            std::fs::write(desk.config(), CONFIG).unwrap();
            for herd in ["alpha", "beta"] {
                let definition = "repo = \"/r\"\n";
                let created = (desk.authority.herds()).create(herd, definition, &[], &|| Ok(()));
                created.unwrap();
            }
            let lock = crate::host_loop::take_host_lock(desk.dir.path()).unwrap();
            let told = HostFile::write(&desk.sharing()).unwrap();
            Desk {
                host: Some((lock, told)),
                ..desk
            }
        }

        fn config(&self) -> PathBuf {
            self.dir.path().join("config.toml")
        }

        fn config_text(&self) -> String {
            std::fs::read_to_string(self.config()).unwrap()
        }

        fn sharing(&self) -> Sharing {
            Sharing {
                config_dir: self.dir.path().into(),
                state: self.dir.path().into(),
                url: URL.into(),
                key: [0; 32],
                device: "laptop".into(),
                hosted: None,
                serving: None,
            }
        }

        fn record(&self, record: Value) {
            let mut base = json!({
                "name": "lh-1", "pane_id": "w1:p1", "session_id": null, "repo": "/r",
                "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
                "created": "2026-12-17T09:00:00Z", "herd": "alpha",
            });
            for (key, value) in record.as_object().unwrap() {
                base[key] = value.clone();
            }
            let record = serde_json::from_value(base).unwrap();
            self.authority.clone().ledger_mut().record(record).unwrap();
        }

        fn with<T>(&self, run: impl FnOnce(&Ground) -> T) -> T {
            let sharing = self.sharing();
            let log = Placed(&self.log, self.self_hosted, &self.asked);
            let people = || {
                let person = |id: &str, role, removed_at| Person {
                    id: id.into(),
                    name: id.into(),
                    role,
                    github: None,
                    removed_at,
                };
                Ok(RemotePeople {
                    people: vec![
                        person("ann", self.role, None),
                        person("bob", Role::Operator, None),
                        person("eve", Role::Owner, Some("2026-12-01T00:00:00Z".into())),
                    ],
                    you: Some("ann".into()),
                    unread: None,
                })
            };
            run(&Ground {
                sharing: &sharing,
                log: &log,
                authority: &self.authority,
                place: &Place::of(self.dir.path(), self.dir.path(), Some(&sharing.key)),
                home: self.dir.path(),
                places: &self.dir.path().join("places"),
                people: &people,
                agents: None,
            })
        }

        /// What sharing `alpha` printed and how it ended, `answer` typed at a terminal.
        fn share(&self, how: How, answer: &str) -> (Result<()>, String) {
            let mut out = vec![];
            let shared =
                self.with(|ground| share(ground, "alpha", how, &mut answer.as_bytes(), &mut out));
            (shared, String::from_utf8(out).unwrap())
        }

        /// Asserts that sharing `alpha` is refused, saying `why`, and changed nothing.
        fn assert_refused(&self, how: How, why: &[&str]) {
            let (config, herds) = (self.config_text(), self.log.herds().unwrap());
            let (refused, _) = self.share(how, "");
            let said = format!("{:#}", refused.unwrap_err());
            for why in why {
                assert!(said.contains(why), "{said}");
            }
            assert_eq!(self.config_text(), config);
            assert_eq!(self.log.herds().unwrap(), herds);
            assert!(!self.dir.path().join("places/alpha.json").exists());
        }
    }

    const YES: How = How {
        yes: true,
        dry_run: false,
        terminal: false,
    };

    #[test]
    fn sharing_publishes_one_herd_whole_and_leaves_the_rest_private() {
        let desk = Desk::new();
        desk.record(json!({}));
        desk.record(json!({"name": "secret-1", "herd": "beta"}));
        let (shared, said) = desk.share(YES, "");
        shared.unwrap();
        assert!(said.ends_with("shared alpha on https://cloud.example:443; `loopherd host` keeps it up to date there\n"), "{said}");

        assert_eq!(desk.log.herds().unwrap(), ["alpha"]);
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["herd"]["definition"], "repo = \"/r\"\n");
        assert_eq!(state["ledger"]["lh-1"]["herd"], "alpha");
        assert!(!state.to_string().contains("beta"), "{state}");
        let shares = crate::config::shares(&desk.config()).unwrap();
        assert_eq!(shares.keys().collect::<Vec<_>>(), ["alpha"]);
        assert!(matches!(shares["alpha"], Share::Since(_)));
    }

    #[test]
    fn sharing_says_what_goes_up_and_asks_and_only_a_yes_shares() {
        let desk = Desk::new();
        desk.record(json!({}));
        desk.record(json!({"name": "old", "retired": true, "retired_at": "2026-12-18T00:00:00Z"}));
        for text in ["one", "two"] {
            let body = Body::Done { text: text.into() };
            let entry = Entry::new(SystemTime::now(), body);
            desk.authority.mailboxes().append("lh-1", &entry).unwrap();
        }
        let at_a_terminal = How {
            terminal: true,
            ..How::default()
        };
        for answer in ["", "\n", "n\n"] {
            let (shared, said) = desk.share(at_a_terminal, answer);
            assert_eq!(
                shared.unwrap_err().to_string(),
                "not shared; nothing was changed"
            );
            for what in [
                "sends to https://cloud.example:443, where all 2 people on the account can read it",
                "the herd file and 0 prompt files, in full",
                "1 member: whole prompts, parameters, launch arguments, branches, session IDs",
                "2 mailbox entries, in full",
                "pause reasons (not paused now), gate results (0 so far) and handoff times (0 so far)",
                "What had ended before now stays here: 1 run of its members, 0 mailbox entries, and its gate runs",
                "Handoff files, pane contents, transcripts, config.toml, sandbox/ and credentials never go up",
                "Nothing is scanned for secrets or masked",
                "No command undoes this yet",
            ] {
                assert!(said.contains(what), "{what:?} isn't in {said}");
            }
            assert!(!said.contains("Feeding"), "{said}");
            assert_eq!(desk.config_text(), CONFIG);
            assert!(desk.log.herds().unwrap().is_empty());
            assert_eq!(*desk.asked.lock().unwrap(), [""; 0], "its name was sent");
        }
        desk.share(at_a_terminal, "y\n").0.unwrap();
        assert_eq!(desk.log.herds().unwrap(), ["alpha"]);
    }

    #[test]
    fn sharing_again_counts_what_ended_while_the_herd_was_private_as_staying_here() {
        let desk = Desk::new();
        let say = |at: &str, text: &str| {
            let at = humantime::parse_rfc3339(at).unwrap();
            let entry = Entry::new(at, Body::Done { text: text.into() });
            desk.authority.mailboxes().append("lh-1", &entry).unwrap();
        };
        desk.record(json!({}));
        say("2026-12-17T10:00:00Z", "up");
        desk.share(YES, "").0.unwrap();
        crate::config::remove_share(&desk.config(), "alpha").unwrap();
        say("2026-12-17T11:00:00Z", "private");
        desk.record(json!({"retired": true, "retired_at": "2026-12-17T12:00:00Z"}));
        desk.record(json!({
            "created": "2026-12-17T13:00:00Z", "retired": true, "retired_at": "2026-12-17T15:00:00Z",
        }));
        say("2026-12-17T14:00:00Z", "private too");

        let (shared, said) = desk.share(YES, "");
        shared.unwrap();

        for what in [
            "1 member: whole prompts",
            "1 mailbox entry, in full",
            "stays here: 1 run of its members, 2 mailbox entries, and its gate runs",
        ] {
            assert!(said.contains(what), "{what:?} isn't in {said}");
        }
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert!(!state.to_string().contains("private"), "{state}");
    }

    #[test]
    fn only_a_rename_begun_here_is_finished_by_publishing_it() {
        let desk = Desk::new();
        desk.share(YES, "").0.unwrap();
        let left = |new: &str| {
            desk.with(|ground| {
                let moving = Moving::begin(ground, "alpha").unwrap();
                moving.left_unpublished(new).unwrap()
            })
        };
        std::fs::remove_file(desk.dir.path().join("herds/alpha.toml")).unwrap();
        assert!(!left("beta"), "beta is private, and was never alpha");
        desk.with(|ground| {
            let moving = Moving::begin(ground, "alpha").unwrap();
            moving.renames_to("beta").unwrap();
        });
        assert!(left("beta") && !left("gamma"));
        forget_renaming(desk.dir.path(), "beta").unwrap();
        assert!(!left("beta"));
    }

    #[test]
    fn sharing_without_a_terminal_takes_yes() {
        Desk::new().assert_refused(How::default(), &["no terminal", "--yes"]);
    }

    #[test]
    fn a_dry_run_prints_the_events_a_share_then_sends_and_changes_nothing() {
        let desk = Desk::new();
        desk.record(json!({}));
        let dry_run = How {
            dry_run: true,
            ..How::default()
        };
        let (ran, printed) = desk.share(dry_run, "");
        ran.unwrap();
        assert!(desk.log.herds().unwrap().is_empty());
        assert_eq!(desk.config_text(), CONFIG);

        desk.share(YES, "").0.unwrap();
        let sent = desk.log.read_after("alpha", 0).unwrap();
        let sent: Vec<Value> = sent.into_iter().map(|event| event.body).collect();
        let printed: Vec<Value> = printed
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(printed, sent);
    }

    #[test]
    fn sharing_refuses_an_operators_machine_a_missing_host_and_an_undefined_herd() {
        let mut desk = Desk::new();
        desk.role = Role::Operator;
        desk.assert_refused(YES, &["paired as ann's, an operator's", "owner"]);
        desk.role = Role::Owner;
        desk.host = None;
        desk.assert_refused(YES, &["no `loopherd host` runs here", "start it"]);
        let refused = desk
            .with(|ground| share(ground, "gamma", YES, &mut &b""[..], &mut vec![]).unwrap_err());
        assert!(
            refused
                .to_string()
                .contains("no herd file here defines gamma")
        );
    }

    #[test]
    fn sharing_refuses_a_name_another_device_publishes_until_it_removed_it() {
        let desk = Desk::new();
        let defined = json!({"kind": "herd.defined", "definition": "x", "prompts": {}});
        desk.log.append("alpha", "tower-adopt-1", defined).unwrap();
        desk.assert_refused(
            YES,
            &[
                "tower publishes a herd alpha",
                "loopherd herd rename alpha <name>",
            ],
        );
        let removed = json!({"kind": "herd.removed"});
        desk.log.append("alpha", "tower-sync-2", removed).unwrap();
        desk.share(YES, "").0.unwrap();
    }

    #[test]
    fn sharing_refuses_an_event_over_the_clouds_limit_but_not_on_a_self_hosted_authority() {
        let mut desk = Desk::new();
        desk.record(json!({"prompt": "x".repeat(LARGEST_EVENT)}));
        desk.assert_refused(
            YES,
            &["over 65536 bytes", "lh-1's ledger record", "retire lh-1"],
        );
        desk.self_hosted = true;
        desk.share(YES, "").0.unwrap();
    }

    #[test]
    fn sharing_refuses_while_followed_herds_have_unretired_members_here() {
        let desk = Desk::new();
        let cursors = desk.dir.path().join("authority/cursors/0000000000000000");
        std::fs::create_dir_all(&cursors).unwrap();
        std::fs::write(cursors.join("theirs"), "3").unwrap();
        desk.record(json!({"name": "t-1", "herd": "theirs", "host": null}));
        desk.assert_refused(YES, &["t-1", "loopherd retire --close"]);
        desk.record(json!({"name": "t-1", "herd": "theirs", "retired": true}));
        desk.share(YES, "").0.unwrap();
    }

    #[test]
    fn a_first_publish_that_sends_nothing_leaves_the_herd_private() {
        let full = || LogError::QuotaExceeded {
            write_id: "laptop-adopt-1".into(),
            message: "the account is full".into(),
        };
        let desk = Desk::refused([full()]);
        desk.assert_refused(
            YES,
            &[
                "alpha stays private: nothing of it went up",
                "the account is full",
            ],
        );
        assert!(desk.log.herds().unwrap().is_empty());
    }

    #[test]
    fn a_first_publish_cut_short_says_so_and_running_it_again_finishes_it() {
        let desk = Desk::new();
        desk.record(json!({}));
        desk.log.refuse_after(
            1,
            LogError::QuotaExceeded {
                write_id: "laptop-adopt-1".into(),
                message: "the account is full".into(),
            },
        );
        let (cut_short, _) = desk.share(YES, "");
        let said = format!("{:#}", cut_short.unwrap_err());
        assert!(
            said.contains("alpha is listed in [shared], but not all of it went up"),
            "{said}"
        );
        let shares = crate::config::shares(&desk.config()).unwrap();

        // Without --yes or a terminal, as it was agreed to.
        let (finished, _) = desk.share(How::default(), "");
        finished.unwrap();
        assert_eq!(crate::config::shares(&desk.config()).unwrap(), shares);
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["ledger"]["lh-1"]["name"], "lh-1");
        let (again, said) = desk.share(How::default(), "");
        again.unwrap();
        assert_eq!(
            said,
            "alpha is shared on https://cloud.example:443 already, and up to date there\n"
        );
    }

    #[test]
    fn removing_a_shared_herd_publishes_its_removal_then_unlists_it() {
        let desk = Desk::new();
        desk.record(json!({"retired": true, "retired_at": "2100-01-01T00:00:00Z"}));
        desk.share(YES, "").0.unwrap();
        desk.with(|ground| Moving::begin(ground, "alpha").unwrap().removed())
            .unwrap();
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert!(state["herd"].is_null() && state["ledger"].as_object().unwrap().is_empty());
        assert!(crate::config::shares(&desk.config()).unwrap().is_empty());
    }

    #[test]
    fn renaming_a_shared_herd_keeps_it_shared_under_its_new_name() {
        let desk = Desk::new();
        desk.share(YES, "").0.unwrap();
        let shares = crate::config::shares(&desk.config()).unwrap();
        desk.with(|ground| {
            let moving = Moving::begin(ground, "alpha").unwrap();
            moving.refuse_taken("gamma").unwrap();
            moving.renamed("gamma")
        })
        .unwrap();
        assert!(desk.log.snapshot("alpha").unwrap().state["herd"].is_null());
        let renamed = crate::config::shares(&desk.config()).unwrap();
        assert_eq!(renamed.keys().collect::<Vec<_>>(), ["gamma"]);
        assert_eq!(renamed["gamma"], shares["alpha"]);
    }

    #[test]
    fn a_shared_herd_isnt_renamed_to_a_name_another_device_publishes() {
        let desk = Desk::new();
        desk.share(YES, "").0.unwrap();
        let defined = json!({"kind": "herd.defined", "definition": "x", "prompts": {}});
        desk.log.append("gamma", "tower-adopt-1", defined).unwrap();
        let taken = desk.with(|ground| {
            Moving::begin(ground, "alpha")
                .unwrap()
                .refuse_taken("gamma")
        });
        assert!(
            taken
                .unwrap_err()
                .to_string()
                .contains("tower publishes a herd gamma")
        );
    }
}
