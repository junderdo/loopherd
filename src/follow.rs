//! Which of the authority's herds this machine follows: `loopherd authority
//! follow` and `unfollow`, and what `join` says of them (D508 item 9).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

use anyhow::{Result, bail};

use crate::host_loop::outbox::Outbox;
use crate::joined::Place;
use crate::ledger::AgentRecord;

/// The machine whose `follow` changes.
pub struct Ground<'a> {
    pub config_dir: &'a Path,
    /// What its members did that the authority may lack.
    pub outbox: &'a Outbox,
    /// Reads this machine's ledger as it is now.
    pub members: &'a dyn Fn() -> Result<BTreeMap<String, AgentRecord>>,
    /// The authority it joined.
    pub url: &'a str,
    /// Its place on that authority, as last synced.
    pub place: &'a Place,
    /// Syncs the herds by what `config.toml` says now.
    pub sync: &'a dyn Fn() -> Result<Synced>,
}

/// This machine's place once synced, or as last synced while that fails.
pub struct Synced {
    pub place: Place,
    pub fresh: bool,
}

/// Fails for a name no herd can have, or that a herd file here has, since
/// only other machines' herds are followed.
pub fn refuse_own(place: &Place, herd: &str) -> Result<()> {
    if !crate::herd_log::is_name(herd) {
        bail!("refused: {herd:?} can't be a herd's name");
    }
    if place.defines(herd) {
        bail!(
            "refused: this machine has a herd {herd} of its own, in {}, and follows only herds \
             other machines publish",
            place.defined_in(herd).display()
        );
    }
    Ok(())
}

/// Fails while this machine has unretired members of `herd`, or writes of
/// its members' that the authority lacks: unfollowed, nothing would send them.
/// Returns how many it has that the herd's publisher, perhaps gone for good,
/// hasn't answered.
pub fn refuse_in_use(
    outbox: &Outbox,
    members: &BTreeMap<String, AgentRecord>,
    herd: &str,
) -> Result<usize> {
    let running = |r: &&AgentRecord| !r.retired && r.herd.as_deref() == Some(herd);
    let names: Vec<&str> = (members.values().filter(running))
        .map(|record| record.name.as_str())
        .collect();
    if !names.is_empty() {
        bail!(
            "refused: this machine runs members of {herd}: {}; retire them before it stops \
             following the herd",
            names.join(", ")
        );
    }
    let unsettled = outbox.unsettled(herd)?;
    if unsettled.unsent > 0 {
        let why = unsettled.held.map(|why| format!(" ({why})"));
        bail!(
            "refused: the authority doesn't have all that {herd}'s members here did yet; try \
             again once `loopherd host` has sent it{}",
            why.unwrap_or_default()
        );
    }
    Ok(unsettled.unanswered)
}

/// Says what this machine won't hear of `unanswered` writes of `herd`'s members here.
pub fn say_unanswered(herd: &str, unanswered: usize, out: &mut dyn Write) -> Result<()> {
    if unanswered > 0 {
        let writes = match unanswered {
            1 => "1 write".to_string(),
            many => format!("{many} writes"),
        };
        writeln!(
            out,
            "the machine that publishes {herd} hasn't answered {writes} of its members here; it \
             can still take them, but this machine won't say so if it refuses one"
        )?;
    }
    Ok(())
}

/// Follows `herd` too.
pub fn follow(ground: &Ground, herd: &str, out: &mut dyn Write) -> Result<()> {
    let url = ground.url;
    refuse_own(ground.place, herd)?;
    let listed = ground.place.follow_list();
    let changes = listed.is_some_and(|listed| !listed.contains(herd));
    if changes {
        let herds = listed.into_iter().flatten().cloned();
        let herds: BTreeSet<String> = herds.chain([herd.to_string()]).collect();
        crate::config::set_follow(&ground.config_dir.join("config.toml"), &herds)?;
    }
    match (listed, changes) {
        (None, _) => writeln!(out, "this machine follows every herd on {url} already")?,
        (Some(_), false) => writeln!(out, "this machine follows {herd} already")?,
        (Some(_), true) => writeln!(out, "following {herd} on {url}")?,
    }
    // A herd synced now is followed even if a herd file here takes its name later.
    let synced = (ground.sync)();
    match &synced {
        Ok(synced) if synced.place.follows(herd) => {}
        Ok(synced) if synced.fresh => writeln!(out, "{}", not_there_yet(url, &[herd]))?,
        _ => writeln!(out, "{herd} shows here once this machine reaches {url}")?,
    }
    Ok(())
}

/// Stops following `herd`, listing every other herd followed when there is no list yet.
pub fn unfollow(ground: &Ground, herd: &str, out: &mut dyn Write) -> Result<()> {
    let url = ground.url;
    let (herds, first) = match ground.place.follow_list() {
        Some(listed) => (listed.clone(), None),
        None => {
            let synced = (ground.sync)()?;
            let mut herds = synced.place.live_herds_but(herd)?;
            if synced.place.follows(herd) {
                herds.insert(herd.to_string());
            }
            (herds, Some(synced.fresh))
        }
    };
    if !herds.contains(herd) && !ground.place.follows(herd) {
        bail!(
            "this machine doesn't follow a herd {herd} on {url}; it follows {}",
            named(&herds)
        );
    }
    // Held until `follow` leaves it out, which every start reads once it may go on.
    let _held = ground.place.hold_off_starts(herd)?;
    let unanswered = refuse_in_use(ground.outbox, &(ground.members)()?, herd)?;
    let left: BTreeSet<String> = herds.into_iter().filter(|other| other != herd).collect();
    let config = ground.config_dir.join("config.toml");
    crate::config::set_follow(&config, &left)?;
    writeln!(
        out,
        "unfollowed {herd}; this machine follows {} on {url}",
        named(&left)
    )?;
    if let Some(fresh) = first {
        writeln!(
            out,
            "`follow` in {} lists them now, so a herd published later isn't followed until \
             `loopherd authority follow <herd>`",
            config.display()
        )?;
        if !fresh {
            writeln!(
                out,
                "the herds weren't read from {url} just now, so the list lacks any published \
                 since they last were; add each with `loopherd authority follow <herd>`"
            )?;
        }
    }
    say_unanswered(herd, unanswered, out)
}

/// Says which herds a machine that joined `url` follows, by its `place` once
/// synced, and unless they were `picked` with `--follow`, how to leave one out.
pub fn say_followed(place: &Place, url: &str, picked: bool, out: &mut dyn Write) -> Result<()> {
    let herds = place.live_herds();
    let listed = place.follow_list();
    if picked || listed.is_some_and(BTreeSet::is_empty) {
        writeln!(out, "this machine follows {}", named(&herds))?;
    } else {
        writeln!(
            out,
            "this machine follows {}; to leave one out, run `loopherd authority unfollow <herd>`",
            match (herds.is_empty(), listed) {
                (true, None) => "every herd others publish there, none so far".to_string(),
                _ => named(&herds),
            }
        )?;
    }
    if listed.is_some_and(BTreeSet::is_empty) {
        writeln!(
            out,
            "`follow` in config.toml is empty; to follow one, run `loopherd authority follow \
             <herd>`"
        )?;
    }
    let absent = listed.into_iter().flatten().filter(|h| !herds.contains(*h));
    let absent: Vec<&str> = absent.map(String::as_str).collect();
    if !absent.is_empty() {
        writeln!(out, "{}", not_there_yet(url, &absent))?;
    }
    Ok(())
}

fn not_there_yet(url: &str, herds: &[&str]) -> String {
    format!(
        "{url} has no herd {} now; this machine follows it once one is published",
        herds.join(" or ")
    )
}

fn named(herds: &BTreeSet<String>) -> String {
    match herds.is_empty() {
        true => "no herd".into(),
        false => herds.iter().cloned().collect::<Vec<_>>().join(", "),
    }
}
