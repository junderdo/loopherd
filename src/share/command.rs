//! `loopherd herd share <herd>`: publish one herd of this machine's to the
//! authority it joined, while the herd runs (D508 items 6, 7, 12 and 15).

use std::cell::{Cell, RefCell};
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
use crate::host_loop::pace::{Clock, Pace};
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
    pub clock: &'a dyn Clock,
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
    /// Whether what is printed goes to a terminal, whose last line can be written again.
    pub live: bool,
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
        say_what_goes_up(herd, url, people, (&observed, &folded), left, out)?;
        agree(herd, how, input, out)?;
    }

    let _sending = (sharing.sending(herd))
        .with_context(|| format!("another loopherd is sending {herd} to {url}; try again later"))?;
    let (share, relisted) = {
        let _held = sharing.publishing()?;
        // Read again, as it may have been listed or taken off while this asked.
        match sharing.now()?.get(herd).copied() {
            Some(share) => (share, true),
            None => (list(ground, herd)?, false),
        }
    };
    let pace = match listing.self_hosted {
        true => Pace::until_refused(ground.clock.now()),
        false => Pace::of_cloud(ground.clock.now()),
    };
    let (published, may_have_sent) = {
        let progress = Progress::new(how.live, ground.clock, out);
        let tell = |landed, of| progress.tell(landed, of);
        let mirror = mirror.paced(pace, ground.clock).reporting(&tell);
        let published = mirror.publish(herd, share, ground.agents, TRIES);
        progress.end();
        (published, mirror.may_have_sent())
    };
    if let Err(e) = published {
        if may_have_sent || relisted {
            return Err(e.context(format!(
                "{herd} is listed in [shared], but not all of it went up; `loopherd host` goes \
                 on sending the rest, and running this again finishes it"
            )));
        }
        let unlist = || -> Result<()> {
            let _held = sharing.publishing()?;
            crate::config::remove_share(&ground.config(), herd)?;
            Ok(())
        };
        let private = format!("{herd} stays private: nothing of it went up to {url}");
        return Err(e.context(match unlist() {
            Ok(()) => match requests::forget_place(ground.places, herd) {
                Ok(()) => private,
                Err(left) => {
                    format!("{private}; its place among the requests is still kept: {left:#}")
                }
            },
            Err(left) => format!(
                "nothing of {herd} went up to {url}, but {herd} is still listed in [shared], so \
                 `loopherd host` will send it; to keep it private, delete its line there from {} \
                 now ({left:#})",
                ground.config().display()
            ),
        }));
    }
    writeln!(
        out,
        "shared {herd} on {url}; `loopherd host` keeps it up to date there"
    )?;
    Ok(())
}

/// Says how many events went up, of how many: on a terminal in one line that
/// is written over, elsewhere in a line at the start and one a minute at most.
struct Progress<'a> {
    live: bool,
    clock: &'a dyn Clock,
    out: RefCell<&'a mut dyn Write>,
    /// When a line was last written, and the longest so far.
    said: Cell<Option<Instant>>,
    longest: Cell<usize>,
    /// The most events there have been to send.
    most: Cell<usize>,
}

impl<'a> Progress<'a> {
    const EVERY: Duration = Duration::from_secs(60);

    fn new(live: bool, clock: &'a dyn Clock, out: &'a mut dyn Write) -> Progress<'a> {
        Progress {
            live,
            clock,
            out: RefCell::new(out),
            said: Cell::new(None),
            longest: Cell::new(0),
            most: Cell::new(0),
        }
    }

    /// A failed write is left at that, as the events go up all the same.
    fn tell(&self, landed: usize, of: usize) {
        if of == 0 {
            return;
        }
        // Those that landed unanswered are in neither count.
        let most = of.max(self.most.get());
        let (landed, of) = (landed + most - of, most);
        self.most.set(most);
        let now = self.clock.now();
        let line = match of {
            1 => format!("sent {landed} of 1 event"),
            of => format!("sent {landed} of {of} events"),
        };
        let mut out = self.out.borrow_mut();
        let due = (self.said.get()).is_none_or(|said| now - said >= Progress::EVERY);
        let _ = match self.live {
            true => {
                // Over all of a longer one.
                let width = self.longest.get().max(line.len());
                self.longest.set(width);
                write!(out, "\r{line:<width$}").and_then(|()| out.flush())
            }
            false if due => writeln!(out, "{line}"),
            false => return,
        };
        self.said.set(Some(now));
    }

    /// Ends the line that is written over.
    fn end(&self) {
        if self.live && self.said.get().is_some() {
            let _ = writeln!(self.out.borrow_mut());
        }
    }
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
        let (events, observed, left) = mirror.first_events(herd, share, &folded, None)?;
        anyhow::Ok((events, observed, left, folded))
    };
    let (events, observed, left, folded) = lacks(share)?;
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
            let goes = (&observed, &folded);
            say_what_goes_up(herd, ON, here.count(), goes, left, out)?;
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
    _sending: crate::lock::Lock,
}

impl<'a> Moving<'a> {
    /// Fails, before anything changes here, when `herd`'s log can't be read.
    pub fn begin(ground: &'a Ground, herd: &'a str) -> Result<Moving<'a>> {
        let url = &ground.sharing.url;
        ground.sharing.now()?;
        let pace = Pace::until_refused(ground.clock.now());
        let mirror = ground.mirror().paced(pace, ground.clock);
        mirror.folded(herd).with_context(|| {
            format!(
                "nothing was changed: {herd} is shared on {url}, which has to be told; try again \
                 once it can be reached"
            )
        })?;
        let sending = ground.sharing.sending(herd).with_context(|| {
            format!("nothing was changed: another loopherd is sending {herd} to {url}")
        })?;
        mirror.hold()?;
        Ok(Moving {
            ground,
            herd,
            mirror,
            _sending: sending,
        })
    }

    fn renaming(&self, new: &str) -> Renaming {
        Renaming {
            old: self.herd.into(),
            new: new.into(),
            url: self.ground.sharing.url.clone(),
        }
    }

    /// Notes that the herd became `new` here, for [`Moving::left_unpublished`]
    /// once its publishing is interrupted. Only then, as until its file moved a
    /// `new` may be one written by hand, which nobody agreed to share.
    pub fn renamed_to(&self, new: &str) -> Result<()> {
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

/// Says what of `herd` goes to `url`: `observed`, where the log holds `folded`.
fn say_what_goes_up(
    herd: &str,
    url: &str,
    people: usize,
    (observed, folded): (&Value, &Value),
    left: Left,
    out: &mut dyn Write,
) -> Result<()> {
    let len = |value: &Value| match value {
        Value::Array(list) => list.len(),
        Value::Object(object) => object.len(),
        _ => 0,
    };
    let entries = (observed["mailboxes"].as_object().into_iter())
        .flatten()
        // Those the log dropped only hold their place.
        .map(|(member, entries)| {
            len(entries).saturating_sub(crate::herd_state::mailboxes::start(folded, member))
        })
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
    use std::sync::atomic::Ordering::SeqCst;

    use serde_json::json;

    use super::*;
    use crate::authority::EmbeddedAuthority;
    use crate::herd_log::LogError;
    use crate::report::{Body, Entry};
    use crate::serve::Person;
    use crate::share::HostFile;
    use crate::test_fakes::{FarLog, RefusingLog};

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
        /// Why the list of people is only the last one read.
        unread: Option<String>,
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
                unread: None,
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
                    unread: self.unread.clone(),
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
                clock: &crate::host_loop::pace::SystemClock,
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
        live: false,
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
            moving.renamed_to("beta").unwrap();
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
    fn a_herd_is_shared_while_a_followed_herds_member_runs_here_which_never_goes_up() {
        let desk = Desk::new();
        let cursors = desk.dir.path().join("authority/cursors/0000000000000000");
        std::fs::create_dir_all(&cursors).unwrap();
        std::fs::write(cursors.join("theirs"), "3").unwrap();
        desk.record(json!({"name": "t-1", "herd": "theirs", "host": null}));

        desk.share(YES, "").0.unwrap();

        assert_eq!(desk.log.herds().unwrap(), ["alpha"]);
        let events = desk.log.read_after("alpha", 0).unwrap();
        assert!(events.iter().all(|e| e.body["member"] != "t-1"));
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

    #[test]
    fn what_goes_up_leaves_out_the_entries_the_log_dropped() {
        let desk = Desk::new();
        desk.record(json!({}));
        for n in 0..502 {
            let body = Body::Done {
                text: n.to_string(),
            };
            let entry = Entry::new(SystemTime::now(), body);
            desk.authority.mailboxes().append("lh-1", &entry).unwrap();
        }
        let (shared, said) = desk.share(YES, "");
        shared.unwrap();
        assert!(said.contains("502 mailbox entries, in full"), "{said}");
        crate::config::remove_share(&desk.config(), "alpha").unwrap();

        let (shared, said) = desk.share(YES, "");

        shared.unwrap();
        assert!(said.contains("500 mailbox entries, in full"), "{said}");
    }

    /// `RefusingLog`, rate-limited until `loopherd host` could publish.
    struct Limited<'a> {
        inner: &'a RefusingLog,
        /// Told once it refused one.
        refused: std::sync::mpsc::Sender<()>,
        host_published: &'a std::sync::atomic::AtomicBool,
        asked: Instant,
    }

    impl HerdLog for Limited<'_> {
        fn append(
            &self,
            herd: &str,
            write_id: &str,
            body: Value,
        ) -> Result<crate::herd_log::Appended, LogError> {
            if self
                .host_published
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return self.inner.append(herd, write_id, body);
            }
            let waited = self.asked.elapsed();
            assert!(waited < Duration::from_secs(20), "the host never could");
            let _ = self.refused.send(());
            Err(LogError::RateLimited {
                write_id: write_id.into(),
                retry_after_ms: 1,
            })
        }
        fn read_after(
            &self,
            herd: &str,
            cursor: u64,
        ) -> Result<Vec<crate::herd_log::Event>, LogError> {
            self.inner.read_after(herd, cursor)
        }
        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.inner.snapshot(herd)
        }
        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.inner.herds()
        }
        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.inner.compact(herd, through)
        }
    }

    /// Runs `publish` on a log that is rate-limited until a host's pass gets its turn.
    fn while_rate_limited(desk: &Desk, publish: &dyn Fn(&Ground)) {
        let published = std::sync::atomic::AtomicBool::new(false);
        let (refused, limited) = std::sync::mpsc::channel();
        desk.with(|ground| {
            let (sharing, published) = (ground.sharing.clone(), &published);
            std::thread::scope(|scope| {
                let host = scope.spawn(move || {
                    limited.recv_timeout(Duration::from_secs(20)).unwrap();
                    let _held = sharing.publishing().unwrap();
                    published.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                let log = Limited {
                    inner: &desk.log,
                    refused,
                    host_published: published,
                    asked: Instant::now(),
                };
                publish(&Ground {
                    log: &log,
                    ..*ground
                });
                host.join().unwrap();
            });
        });
    }

    #[test]
    fn the_host_publishes_its_other_herds_while_a_share_waits_out_a_rate_limit() {
        let desk = Desk::new();
        desk.record(json!({}));
        while_rate_limited(&desk, &|ground| {
            share(ground, "alpha", YES, &mut &b""[..], &mut vec![]).unwrap();
        });
        let state = desk.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["ledger"]["lh-1"]["name"], "lh-1");

        while_rate_limited(&desk, &|ground| {
            let moving = Moving::begin(ground, "alpha").unwrap();
            moving.removed().unwrap();
        });
        assert!(desk.log.snapshot("alpha").unwrap().state["herd"].is_null());
    }

    #[test]
    fn a_share_refused_for_good_after_a_rate_limit_leaves_the_herd_private() {
        let desk = Desk::refused([
            LogError::RateLimited {
                write_id: String::new(),
                retry_after_ms: 1,
            },
            LogError::QuotaExceeded {
                write_id: String::new(),
                message: "20 herds".into(),
            },
        ]);

        // The host leaves the herd to the command, so it sent none of it meanwhile.
        desk.assert_refused(YES, &["alpha stays private", "20 herds"]);
    }

    /// The log of an authority that can't be reached.
    struct Down;

    impl Down {
        fn why<T>() -> Result<T, LogError> {
            Err(LogError::Transport("connection refused".into()))
        }
    }

    impl HerdLog for Down {
        fn append(
            &self,
            _: &str,
            _: &str,
            _: Value,
        ) -> Result<crate::herd_log::Appended, LogError> {
            Down::why()
        }
        fn read_after(&self, _: &str, _: u64) -> Result<Vec<crate::herd_log::Event>, LogError> {
            Down::why()
        }
        fn snapshot(&self, _: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            Down::why()
        }
        fn herds(&self) -> Result<Vec<String>, LogError> {
            Down::why()
        }
        fn compact(&self, _: &str, _: u64) -> Result<(), LogError> {
            Down::why()
        }
    }

    #[test]
    fn a_removal_or_rename_begins_only_once_the_authority_can_be_read() {
        let desk = Desk::new();
        desk.share(YES, "").0.unwrap();
        desk.with(|ground| {
            let down = Down;
            let ground = Ground {
                log: &down,
                ..*ground
            };
            let Err(e) = Moving::begin(&ground, "alpha") else {
                panic!("began with the authority down");
            };
            assert!(format!("{e:#}").contains("nothing was changed"), "{e:#}");
        });
    }

    #[test]
    fn a_first_publish_leaves_out_what_another_herd_left_under_a_name() {
        let desk = Desk::new();
        let marks = desk.authority.mailboxes();
        marks.marks().write("lh-1", "seen", "private").unwrap();
        let handoff = crate::handoff::path(desk.dir.path(), "lh-1");
        std::fs::create_dir_all(handoff.parent().unwrap()).unwrap();
        std::fs::write(handoff, "private").unwrap();
        // Begun once both were written, which are beta's run's so.
        desk.record(json!({
            "created": "2099-01-01T00:00:00Z",
            "earlier": [{
                "name": "lh-1", "pane_id": "w1:p1", "session_id": null, "repo": "/private",
                "worktree": null, "workspace": "w1", "prompt": "private", "prompt_sent": true,
                "created": "2026-12-16T09:00:00Z", "herd": "beta", "retired": true,
            }],
        }));
        // As one shared before herds were shared from a time on.
        let config = desk.config();
        crate::config::set_share(&config, "alpha", Share::Whole).unwrap();

        desk.share(YES, "").0.unwrap();

        let state = desk.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["ledger"]["lh-1"]["created"], "2099-01-01T00:00:00Z");
        assert!(state["ledger"]["lh-1"]["earlier"].is_null(), "{state}");
        assert!(state["marks"]["lh-1"].is_null(), "{state}");
        assert!(state["handoffs"]["lh-1"].is_null(), "{state}");
    }

    /// A log that takes a write only while [`Sharing::sending`] is held for
    /// its herd, and keeps for each whether [`Sharing::publishing`] was too.
    struct Guarded<'a>(&'a RefusingLog, PathBuf, Mutex<Vec<bool>>);

    impl HerdLog for Guarded<'_> {
        fn append(
            &self,
            herd: &str,
            write_id: &str,
            body: Value,
        ) -> Result<crate::herd_log::Appended, LogError> {
            let held = |lock: &str| {
                let lock = crate::lock::open(&self.1.join("authority").join(lock)).unwrap();
                crate::lock::Lock::try_take(lock).unwrap().is_none()
            };
            let lock = format!("sending/{herd}.lock");
            assert!(held(&lock), "{write_id} sent without the lock");
            self.2.lock().unwrap().push(held("publish.lock"));
            self.0.append(herd, write_id, body)
        }
        fn read_after(
            &self,
            herd: &str,
            cursor: u64,
        ) -> Result<Vec<crate::herd_log::Event>, LogError> {
            self.0.read_after(herd, cursor)
        }
        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.0.snapshot(herd)
        }
        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.0.herds()
        }
        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.0.compact(herd, through)
        }
    }

    #[test]
    fn a_share_a_hosts_pass_and_a_removal_each_write_only_while_no_other_can() {
        let desk = Desk::new();
        std::fs::create_dir_all(desk.dir.path().join("authority")).unwrap();
        let log = Guarded(&desk.log, desk.dir.path().into(), Mutex::default());
        desk.with(|ground| {
            let ground = Ground {
                log: &log,
                ..*ground
            };
            share(&ground, "alpha", YES, &mut &b""[..], &mut vec![]).unwrap();
            let kept_from_the_host = std::mem::take(&mut *log.2.lock().unwrap());
            assert_eq!(kept_from_the_host, [false], "the host can't go on");

            desk.record(json!({}));
            let pass = ground.mirror().pass(None);
            assert_eq!(pass.failed, Vec::<String>::new());
            let state = desk.log.snapshot("alpha").unwrap().state;
            assert_eq!(state["ledger"]["lh-1"]["name"], "lh-1");

            let moving = Moving::begin(&ground, "alpha").unwrap();
            moving.removed().unwrap();
        });
        assert!(desk.log.snapshot("alpha").unwrap().state["herd"].is_null());
    }

    #[test]
    fn a_herd_of_a_followed_ones_name_isnt_shared() {
        let desk = Desk::new();
        let place = Place::of(desk.dir.path(), desk.dir.path(), Some(&[0; 32]));
        std::fs::create_dir_all(&place.cursors).unwrap();
        let followed = json!({
            "cursor": 1,
            "state": {"herd": {"definition": "repo = \"/theirs\"\n", "prompts": {}}},
        });
        std::fs::write(place.cursors.join("alpha"), followed.to_string()).unwrap();

        desk.assert_refused(YES, &["this machine follows a herd alpha", "herd rename"]);
    }

    #[test]
    fn a_herd_isnt_shared_while_who_would_read_it_is_only_what_was_last_read() {
        let desk = Desk {
            unread: Some("the authority didn't answer".into()),
            ..Desk::new()
        };
        desk.assert_refused(
            YES,
            &["can't tell who would read it: the authority didn't answer"],
        );
    }

    #[test]
    fn what_a_log_held_before_its_herd_was_shared_is_passed_over() {
        let desk = Desk::new();
        let asked = json!({"kind": "request", "verb": "pause", "reason": "old"});
        desk.log.append("alpha", "phone-1", asked).unwrap();

        desk.share(YES, "").0.unwrap();

        let place = std::fs::read_to_string(desk.dir.path().join("places/alpha.json")).unwrap();
        let place: Value = serde_json::from_str(&place).unwrap();
        assert_eq!(place["cursor"], 1, "{place}");
    }

    #[test]
    fn a_herd_shared_anew_has_its_feed_wait_for_the_host_to_read_who_holds_its_names() {
        let desk = Desk::new();
        let known = json!({"url": URL, "herds": {"alpha": {}}}).to_string();
        std::fs::write(desk.dir.path().join("authority/grants.json"), known).unwrap();
        let waits = || {
            let grants = crate::grants::Grants::new(desk.dir.path(), URL);
            grants.unsettled("alpha").unwrap()
        };
        assert!(!waits());

        desk.share(YES, "").0.unwrap();

        assert!(waits());
    }

    #[test]
    fn sharing_refuses_a_host_that_is_older_or_began_before_the_join() {
        let desk = Desk::new();
        let file = desk.dir.path().join("authority/host.json");
        let told: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        for (key, before) in [
            ("url", json!("https://old.example:443")),
            ("device", json!("laptop-2")),
            ("records_grants", json!(false)),
            ("hosts_members", json!(false)),
            ("leaves_sending", json!(false)),
        ] {
            let mut told = told.clone();
            told[key] = before;
            std::fs::write(&file, told.to_string()).unwrap();
            desk.assert_refused(YES, &["is an older one, or was started before"]);
        }
        // Another spelling of the authority joined is that authority.
        let mut told = told;
        told["url"] = json!("https://Cloud.Example:443");
        std::fs::write(&file, told.to_string()).unwrap();
        desk.share(YES, "").0.unwrap();
    }

    #[test]
    fn nothing_is_shared_once_this_machine_is_paired_as_another_device() {
        let desk = Desk::new();
        let client = desk.dir.path().join("authority/client.json");
        let paired = |device: &str| {
            let text = json!({"url": URL, "device": device}).to_string();
            std::fs::write(&client, text).unwrap();
        };
        paired("laptop");
        desk.sharing().now().unwrap();
        paired("laptop-2");
        let why = format!("{:#}", desk.sharing().now().unwrap_err());
        assert!(why.contains("paired as laptop-2 now, not laptop"), "{why}");
        desk.assert_refused(YES, &["paired as laptop-2 now"]);
    }

    /// A desk whose herd has eight members with `entries` mailbox entries each, of about 400 bytes.
    fn busy_desk(entries: usize) -> Desk {
        let desk = Desk::new();
        for member in 0..8 {
            let name = format!("lh-{member}");
            desk.record(json!({"name": name}));
            for n in 0..entries {
                let text = format!("{n} {}", "x".repeat(300));
                let entry = Entry::new(SystemTime::now(), Body::Done { text });
                desk.authority.mailboxes().append(&name, &entry).unwrap();
            }
        }
        desk
    }

    /// Shares `alpha` on `far`, by its clock; returns how that ended and what it printed.
    fn share_far(desk: &Desk, far: &FarLog, how: How) -> (Result<()>, String) {
        let mut out = vec![];
        let shared = desk.with(|ground| {
            let ground = Ground {
                log: far,
                clock: far,
                ..*ground
            };
            share(&ground, "alpha", how, &mut &b""[..], &mut out)
        });
        (shared, String::from_utf8(out).unwrap())
    }

    /// Asserts that `far` holds what a dry run prints for `desk`, each event once and in that order.
    fn assert_whole_and_in_order(desk: &Desk, far: &FarLog, why: &str) {
        let dry_run = How {
            dry_run: true,
            ..How::default()
        };
        let printed = Desk::share(desk, dry_run, "").1;
        let whole: Vec<Value> = printed
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let sent = far.inner.inner.read_after("alpha", 0).unwrap();
        let sent: Vec<Value> = sent.into_iter().map(|event| event.body).collect();
        let differs = whole.iter().zip(&sent).position(|(a, b)| a != b);
        assert_eq!(differs, None, "{why}: the first out of place");
        assert_eq!(sent.len(), whole.len(), "{why}");
    }

    /// Runs `breaks` once the first event is about to go up.
    struct AsItBegins<F: FnMut()>(Vec<u8>, F);

    impl<F: FnMut()> Write for AsItBegins<F> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let begun = |said: &[u8]| String::from_utf8_lossy(said).contains("sent 0 of ");
            let before = begun(&self.0);
            self.0.extend(bytes);
            if !before && begun(&self.0) {
                self.1();
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What `herd share` ends with when the authority refuses the herd and
    /// `in_the_way`, a file under the desk's directory, can't be opened by then.
    fn refused_with(desk: &Desk, in_the_way: &str) -> String {
        let path = desk.dir.path().join(in_the_way);
        let mut out = AsItBegins(vec![], || {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
        });
        let shared = desk.with(|ground| share(ground, "alpha", YES, &mut &b""[..], &mut out));
        assert!(path.is_dir(), "{in_the_way}");
        format!("{:#}", shared.unwrap_err())
    }

    fn too_many_herds() -> LogError {
        LogError::QuotaExceeded {
            write_id: "laptop-adopt-1".into(),
            message: "20 herds".into(),
        }
    }

    #[test]
    fn a_share_that_cant_take_the_herd_off_the_list_again_says_why_it_failed_and_what_to_do() {
        let desk = Desk::refused([too_many_herds()]);

        let said = refused_with(&desk, "authority/publish.lock");

        let config = desk.config().display().to_string();
        for what in [
            "20 herds",
            "nothing of alpha went up",
            "alpha is still listed in [shared]",
            "delete its line there from",
            &config,
            "publish.lock",
        ] {
            assert!(said.contains(what), "no {what:?}: {said}");
        }
        assert!(!said.contains("stays private"), "{said}");
        let shares = crate::config::shares(&desk.config()).unwrap();
        assert!(shares.contains_key("alpha"));
    }

    #[test]
    fn a_share_that_cant_forget_its_place_again_says_why_it_failed_and_that_the_herd_is_private() {
        let desk = Desk::refused([too_many_herds()]);

        let said = refused_with(&desk, "places/alpha.json");

        for what in ["20 herds", "alpha stays private", "alpha.json"] {
            assert!(said.contains(what), "no {what:?}: {said}");
        }
        assert_eq!(crate::config::shares(&desk.config()).unwrap().len(), 0);
    }

    #[test]
    fn a_line_on_a_terminal_leaves_nothing_of_a_longer_one_and_its_total_never_shrinks() {
        let mut out = vec![];
        let far = FarLog::new(0.0);
        let progress = Progress::new(true, &far, &mut out);
        // 60 of them landed unanswered as the connection was cut.
        for (landed, of) in [(0, 1000), (940, 1000), (940, 940), (950, 960), (960, 960)] {
            progress.tell(landed, of);
        }
        progress.end();
        drop(progress);

        let said = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = said.trim_start_matches('\r').split(['\r', '\n']).collect();
        let shown: Vec<&str> = lines.iter().map(|line| line.trim_end()).collect();
        assert_eq!(shown[1], "sent 940 of 1000 events");
        assert_eq!(shown[2], "sent 1000 of 1000 events");
        let widths: Vec<usize> = lines
            .iter()
            .map(|line| line.len())
            .filter(|l| *l > 0)
            .collect();
        assert!(widths.is_sorted(), "{lines:?}");
        assert!(!said.contains("of 9"), "{said:?}");
    }

    #[test]
    fn a_busy_herd_goes_up_about_as_fast_as_a_far_cloud_takes_it() {
        let desk = busy_desk(500);
        // Also one written to so much just before that it takes nothing at once.
        for burst in [100.0, 0.0] {
            let far = FarLog::new(burst);
            desk.with(|ground| {
                crate::config::remove_share(&ground.config(), "alpha").unwrap();
            });
            share_far(&desk, &far, YES).0.unwrap();

            let sent = far.inner.inner.snapshot("alpha").unwrap().cursor;
            assert!(sent > 4000, "{sent}");
            let allowed = (sent as f64 - burst) / FarLog::PER_SECOND;
            let took = far.elapsed().as_secs_f64();
            assert!(
                took <= 1.5 * allowed,
                "{took} s, where {allowed} s would do"
            );
            assert_eq!(far.refused.load(SeqCst), 0);
            assert_whole_and_in_order(&desk, &far, "burst");
        }
    }

    #[test]
    fn events_land_once_and_in_order_though_some_are_refused_as_too_fast_with_others_behind_them() {
        let desk = busy_desk(30);
        let far = FarLog::new(0.0);
        *far.drained_after.lock().unwrap() = vec![30, 31, 75, 120, 121, 200];

        share_far(&desk, &far, YES).0.unwrap();

        assert!(far.drained_after.lock().unwrap().is_empty());
        assert!(far.refused.load(SeqCst) > 6, "{:?}", far.refused);
        assert_whole_and_in_order(&desk, &far, "drained");

        // One that has room again before it is through a batch it began to refuse.
        let clean = FarLog::new(f64::INFINITY);
        bring_up(&desk, &clean, "true", By::Share);
        let whole = held(&clean);
        for by in SENDERS {
            let mut slow = FarLog::new(0.0);
            slow.each_takes = Duration::from_millis(30);
            *slow.drained_after.lock().unwrap() = vec![30, 31, 75, 120, 121, 200];
            bring_up(&desk, &slow, "true", by);
            assert!(!slow.overtook.lock().unwrap().is_empty(), "{by:?}");
            assert_as_unrefused(&slow, &whole, &format!("slow {by:?}"));
        }

        // No write ID it used is in the way of what the host sends from then on.
        desk.with(|ground| {
            let ground = Ground {
                log: &far,
                ..*ground
            };
            let host = ground.mirror();
            for n in 0..3 {
                let text = format!("later {n}");
                let entry = Entry::new(SystemTime::now(), Body::Done { text });
                desk.authority.mailboxes().append("lh-7", &entry).unwrap();
                assert_eq!(host.pass(None).failed, Vec::<String>::new(), "{n}");
            }
        });
    }

    #[test]
    fn events_land_once_and_in_order_though_the_connection_is_cut_with_some_on_their_way() {
        let desk = busy_desk(10);
        for cut_after in [0, 1, 7, 20, 21, 63] {
            let far = FarLog::new(100.0);
            *far.cut_after.lock().unwrap() = Some(cut_after);
            desk.with(|ground| {
                crate::config::remove_share(&ground.config(), "alpha").unwrap();
            });

            share_far(&desk, &far, YES).0.unwrap();

            assert_eq!(*far.cut_after.lock().unwrap(), None);
            assert_whole_and_in_order(&desk, &far, &format!("cut after {cut_after}"));
        }
    }

    /// A desk whose herd has three members with 30 mailbox entries each. The
    /// second's name had an earlier run with entries of its own, which ended
    /// before [`SINCE`].
    fn desk_with_an_ended_run() -> Desk {
        let desk = Desk::new();
        let say = |member: &str, minute: &str, n: usize| {
            let at = humantime::parse_rfc3339(&format!("{minute}:{n:02}Z")).unwrap();
            let text = format!("{member} {n}");
            let entry = Entry::new(at, Body::Done { text });
            desk.authority.mailboxes().append(member, &entry).unwrap();
        };
        let (created, retired_at) = ("2026-12-15T09:00:00Z", "2026-12-15T12:00:00Z");
        desk.record(json!({"name": "lh-1", "created": created}));
        (0..5).for_each(|n| say("lh-1", "2026-12-15T10:00", n));
        desk.record(json!({
            "name": "lh-1", "created": created, "retired": true, "retired_at": retired_at,
        }));
        for member in ["lh-0", "lh-1", "lh-2"] {
            desk.record(json!({"name": member}));
            (0..30).for_each(|n| say(member, "2026-12-17T10:00", n));
        }
        desk
    }

    /// When the herds of [`SHARES`] that leave something here were shared.
    const SINCE: &str = "\"2026-12-16T00:00:00Z\"";
    const SHARES: [&str; 2] = [SINCE, "true"];

    /// Who sends a herd.
    #[derive(Clone, Copy, Debug)]
    enum By {
        /// `herd share`, run again for as long as it fails.
        Share,
        /// `herd share`, and the host once that failed.
        ShareThenHost,
        /// The passes of one host.
        Host,
        /// One host after another, each killed once a pass of its own landed something.
        Hosts,
    }

    const SENDERS: [By; 4] = [By::Share, By::ShareThenHost, By::Host, By::Hosts];

    /// Has `by` send `alpha`, listed as `shared`, to `far` until all of it is up.
    fn bring_up(desk: &Desk, far: &FarLog, shared: &str, by: By) {
        let listed = format!("{CONFIG}\n[shared]\nalpha = {shared}\n");
        std::fs::write(desk.config(), listed).unwrap();
        let failed = |_: &usize| share_far(desk, far, YES).0.is_err();
        let most = 100;
        match by {
            By::Share => assert!((0..most).take_while(failed).count() < most),
            By::ShareThenHost if share_far(desk, far, YES).0.is_ok() => {}
            By::ShareThenHost | By::Host | By::Hosts => desk.with(|ground| {
                let ground = Ground {
                    log: far,
                    ..*ground
                };
                let mut host = ground.mirror();
                let mut failed = vec![];
                for _ in 0..most {
                    let before = far.inner.inner.snapshot("alpha").map(|s| s.cursor);
                    let pass = host.pass(None);
                    let after = far.inner.inner.snapshot("alpha").map(|s| s.cursor);
                    if pass.failed.is_empty() && after.is_ok() && before == after {
                        return;
                    }
                    if matches!(by, By::Hosts) && before.ok() != after.clone().ok() {
                        host = ground.mirror();
                    }
                    failed.push((after.ok(), pass.failed));
                }
                panic!("not up after {most} passes: {failed:?}");
            }),
        }
    }

    /// What `far` holds of `alpha`: each event, and the state they fold to.
    fn held(far: &FarLog) -> (Vec<Value>, Value) {
        let events = far.inner.inner.read_after("alpha", 0).unwrap();
        let state = far.inner.inner.snapshot("alpha").unwrap().state;
        (events.into_iter().map(|event| event.body).collect(), state)
    }

    /// Asserts that `far` lacks none of `whole`, folds to `state`, and holds
    /// nothing twice but mailbox entries that landed behind a refused one.
    fn assert_as_unrefused(far: &FarLog, (whole, state): &(Vec<Value>, Value), why: &str) {
        let (sent, folded) = held(far);
        let times = |of: &[Value], event: &Value| of.iter().filter(|e| *e == event).count();
        for event in whole {
            assert!(times(&sent, event) > 0, "{why}: lost {event}");
        }
        assert_eq!(folded, *state, "{why}");
        let overtook = far.overtook.lock().unwrap();
        for event in &sent {
            let again = times(&sent, event) - times(whole, event);
            if again > 0 {
                assert_eq!(event["kind"], "mailbox.appended", "{why}: {event} twice");
                let overtook = times(&overtook, event);
                assert!(again <= overtook, "{why}: {again} {overtook} {event}");
            }
        }
    }

    /// Has each of [`SENDERS`] send a herd listed as `shared` to a log that
    /// refuses some of the writes, for one reason or another.
    fn assert_refusals_leave_no_trace(shared: &str) {
        let desk = desk_with_an_ended_run();
        let reasons = [
            crate::test_fakes::too_fast(),
            LogError::Internal("disk".into()),
            LogError::QuotaExceeded {
                write_id: String::new(),
                message: "the history is full".into(),
            },
            LogError::WriteIdReused(String::new()),
        ];
        // Which writes, by how many arrived before. The herd goes alone, then
        // 20 at a time: a member's record, then its 30 entries.
        let refused: [&[usize]; 14] = [
            &[0],      // the herd
            &[1],      // a member's record, first of its batch
            &[2],      // a mailbox's first entry
            &[21],     // the first of a batch
            &[26],     // in the middle
            &[32],     // a member's record, its entries behind it
            &[40],     // the last of a batch
            &[24, 28], // two of one mailbox
            &[25, 26], // two in a row
            &[24, 36], // two mailboxes
            &[24, 31, 36, 39],
            &[26, 41], // the one refused, again as it is sent again
            &[26, 43], // one sent again
            &[24, 36, 41, 42, 43, 55],
        ];
        for by in SENDERS {
            let clean = FarLog::refusing([], &reasons[0]);
            bring_up(&desk, &clean, shared, by);
            let whole = held(&clean);
            for (n, refused) in refused.into_iter().enumerate() {
                for (m, reason) in reasons.iter().enumerate() {
                    // To a host each is one failed pass, so it takes them in turn.
                    if !matches!(by, By::Share) && (n + by as usize) % reasons.len() != m {
                        continue;
                    }
                    let why = format!("{shared} {by:?} {refused:?} {}", reason.code());
                    let far = FarLog::refusing(refused.iter().copied(), reason);
                    bring_up(&desk, &far, shared, by);
                    assert!(far.refuses.lock().unwrap().is_empty(), "{why}");
                    assert_as_unrefused(&far, &whole, &why);
                }
            }
        }
    }

    #[test]
    fn whichever_write_of_a_batch_is_refused_none_is_lost_of_a_herd_shared_since() {
        assert_refusals_leave_no_trace(SHARES[0]);
    }

    #[test]
    fn whichever_write_of_a_batch_is_refused_none_is_lost_of_a_herd_shared_whole() {
        assert_refusals_leave_no_trace(SHARES[1]);
    }

    #[test]
    fn none_is_lost_when_the_connection_is_cut_in_a_batch_that_has_one_refused() {
        let desk = desk_with_an_ended_run();
        for shared in SHARES {
            for by in SENDERS {
                let clean = FarLog::refusing([], &crate::test_fakes::too_fast());
                bring_up(&desk, &clean, shared, by);
                let whole = held(&clean);
                // Before the one refused, just behind it, later, and at the batch's end.
                for cut_after in [23, 25, 27, 33, 40] {
                    let why = format!("{shared} {by:?} cut after {cut_after}");
                    let far = FarLog::refusing([24], &crate::test_fakes::too_fast());
                    *far.cut_after.lock().unwrap() = Some(cut_after);
                    bring_up(&desk, &far, shared, by);
                    assert_eq!(*far.cut_after.lock().unwrap(), None, "{why}");
                    assert_as_unrefused(&far, &whole, &why);
                }
            }
        }
    }

    /// The log no longer says which entries came behind one it refused.
    #[test]
    fn none_is_lost_when_the_log_is_compacted_before_the_host_goes_on_past_one_refused() {
        let desk = desk_with_an_ended_run();
        let full = LogError::QuotaExceeded {
            write_id: String::new(),
            message: "the history is full".into(),
        };
        for shared in SHARES {
            let clean = FarLog::refusing([], &full);
            bring_up(&desk, &clean, shared, By::Host);
            let (_, whole) = held(&clean);
            for refused in [2, 26, 32, 40] {
                let why = format!("{shared} {refused}");
                let far = FarLog::refusing([refused], &full);
                let listed = format!("{CONFIG}\n[shared]\nalpha = {shared}\n");
                std::fs::write(desk.config(), listed).unwrap();
                share_far(&desk, &far, YES).0.expect_err(&why);
                let log = &far.inner.inner;
                // The last says who publishes the herd.
                let head = log.snapshot("alpha").unwrap().cursor;
                log.compact("alpha", head - 1).unwrap();

                bring_up(&desk, &far, shared, By::Host);

                assert_eq!(log.snapshot("alpha").unwrap().state, whole, "{why}");
            }
        }
    }

    #[test]
    fn a_share_refused_with_events_on_their_way_says_so_and_run_again_sends_each_once_in_order() {
        let desk = busy_desk(10);
        let far = FarLog::new(100.0);
        // As a full history refuses every event from one on.
        *far.inner.full_after.lock().unwrap() = Some(50);

        let (cut_short, _) = share_far(&desk, &far, YES);

        let said = format!("{:#}", cut_short.unwrap_err());
        for what in ["not all of it went up", "running this again finishes it"] {
            assert!(said.contains(what), "{said}");
        }
        assert_eq!(far.inner.inner.snapshot("alpha").unwrap().cursor, 50);
        *far.inner.full_after.lock().unwrap() = None;
        share_far(&desk, &far, How::default()).0.unwrap();
        assert_whole_and_in_order(&desk, &far, "run again");
    }

    #[test]
    fn an_event_of_a_size_an_authority_may_refuse_has_none_on_its_way_behind_it() {
        let desk = Desk::new();
        for text in ["a", &"b".repeat(60_000), "c", "d"] {
            desk.record(json!({}));
            let body = Body::Done { text: text.into() };
            let entry = Entry::new(SystemTime::now(), body);
            desk.authority.mailboxes().append("lh-1", &entry).unwrap();
        }
        let far = FarLog::new(100.0);

        share_far(&desk, &far, YES).0.unwrap();

        // The herd alone, the member with "a", the large one, and the rest.
        assert_eq!(*far.batches.lock().unwrap(), [1, 2, 1, 2]);
    }

    #[test]
    fn a_share_says_how_far_it_has_got_over_and_over_on_a_terminal_and_once_a_minute_elsewhere() {
        let desk = busy_desk(500);
        let far = FarLog::new(0.0);
        let (shared, said) = share_far(&desk, &far, YES);
        shared.unwrap();
        let lines: Vec<&str> = said.lines().filter(|l| l.starts_with("sent ")).collect();
        let total = far.inner.inner.snapshot("alpha").unwrap().cursor;
        assert_eq!(lines[0], format!("sent 0 of {total} events"));
        let minutes = far.elapsed().as_secs() as usize / 60;
        assert!(minutes > 2 && lines.len() <= 1 + minutes, "{lines:?}");
        assert!(lines.len() > 2, "{lines:?}");

        let desk = busy_desk(10);
        let far = FarLog::new(0.0);
        let live = How { live: true, ..YES };
        let (shared, said) = share_far(&desk, &far, live);
        shared.unwrap();
        let total = far.inner.inner.snapshot("alpha").unwrap().cursor;
        let steps = said.matches("\rsent ").count();
        assert!(steps > far.batches.lock().unwrap().len(), "{steps}");
        let end = format!("\rsent {total} of {total} events\nshared alpha on ");
        assert!(said.contains(&end), "{said}");
    }
}
