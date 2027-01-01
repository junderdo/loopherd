//! What an upgrade leaves for the human to place, saved in a file per herd
//! that an agent can work from, and the prompt that hands it over (D518).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::{Migration, Paths};

/// Starts each entry. No text init writes has such a line, so an entry ends
/// at the next one whatever its own text holds.
const ENTRY: &str = "## Change: ";

/// The column the prompt wraps at, past its indent.
const PROMPT_WIDTH: usize = 58;

/// Text an upgrade couldn't place.
#[derive(Clone)]
pub struct Leftover {
    /// Where it belongs, files as absolute paths.
    pub place: String,
    /// Why it wasn't placed.
    pub why: String,
    /// The exact text, or the commands to run.
    pub text: String,
    /// Whether it goes in the lead's prompt, which a lead reads at its start.
    pub for_lead: bool,
}

/// Saves what a run leaves as it goes, so a run stopped partway loses none.
pub struct Leftovers<'a> {
    paths: &'a Paths,
    /// By herd, in the order the run reached them.
    herds: Vec<(String, Left)>,
}

#[derive(Default)]
struct Left {
    saved: BTreeSet<&'static str>,
    /// Changes the file couldn't take, and why.
    unsaved: BTreeMap<&'static str, String>,
    /// Changes the file still lists though they were settled, and why.
    stale: BTreeMap<&'static str, String>,
}

impl<'a> Leftovers<'a> {
    pub fn new(paths: &'a Paths) -> Self {
        Leftovers {
            paths,
            herds: vec![],
        }
    }

    /// Saves `left` as `migration`'s entry for `herd`, over any it had;
    /// `note` is what else an agent must know to place it.
    pub fn save<'l>(
        &mut self,
        herd: &str,
        migration: &Migration,
        left: impl IntoIterator<Item = &'l Leftover>,
        note: &str,
    ) {
        let left: Vec<_> = left.into_iter().collect();
        let entry = entry(herd, migration, &left, note);
        let outcome = self.rewrite(herd, migration.id, Some(entry));
        let herd = self.herd(herd);
        herd.saved.remove(migration.id);
        herd.unsaved.remove(migration.id);
        herd.stale.remove(migration.id);
        match outcome {
            Ok(()) => drop(herd.saved.insert(migration.id)),
            Err(e) => drop(herd.unsaved.insert(migration.id, format!("{e:#}"))),
        }
    }

    /// Takes out `id`'s entry for `herd`: it was made or declined.
    pub fn settle(&mut self, herd: &str, id: &'static str) {
        let outcome = self.rewrite(herd, id, None);
        let herd = self.herd(herd);
        herd.saved.remove(id);
        herd.unsaved.remove(id);
        if let Err(e) = outcome {
            herd.stale.insert(id, format!("{e:#}"));
        }
    }

    /// Ends the run: what couldn't be saved, then the prompt for what was.
    pub fn tell(&self, out: &mut dyn Write) -> Result<()> {
        for (herd, left) in &self.herds {
            let file = self.file(herd);
            if let Some(why) = left.unsaved.values().next() {
                writeln!(
                    out,
                    "\nCouldn't save {herd}'s {} to {} ({why}); place from the text above: {}.",
                    changes(left.unsaved.len()),
                    file.display(),
                    ids(left.unsaved.keys()),
                )?;
            }
            if let Some(why) = left.stale.values().next() {
                writeln!(
                    out,
                    "\nCouldn't update {} ({why}); it still lists what is settled: {}.",
                    file.display(),
                    ids(left.stale.keys()),
                )?;
            }
        }
        let with_some = self.herds.iter().filter(|(_, left)| !left.saved.is_empty());
        let files: Vec<_> = with_some.map(|(herd, _)| self.shown(herd)).collect();
        if files.is_empty() {
            return Ok(());
        }
        let count = self.herds.iter().map(|(_, left)| left.saved.len()).sum();
        let needs = if count == 1 { "needs" } else { "need" };
        let title = format!("{} {needs} a hand", changes(count));
        writeln!(out, "\n{}", crate::divider::divider(&title, self.paths.env))?;
        writeln!(out, "  Paste this to your shepherd:\n")?;
        for line in prompt(&files) {
            writeln!(out, "  {line}")?;
        }
        Ok(())
    }

    fn herd(&mut self, herd: &str) -> &mut Left {
        let at = match self.herds.iter().position(|(name, _)| name == herd) {
            Some(at) => at,
            None => {
                self.herds.push((herd.to_string(), Left::default()));
                self.herds.len() - 1
            }
        };
        &mut self.herds[at].1
    }

    fn file(&self, herd: &str) -> PathBuf {
        let file = self.paths.state.join("upgrades").join(format!("{herd}.md"));
        std::path::absolute(&file).unwrap_or(file)
    }

    /// `herd`'s file as the prompt names it, from `~` when it is in the home.
    fn shown(&self, herd: &str) -> String {
        let file = self.file(herd);
        match file.strip_prefix(&self.paths.home) {
            Ok(rest) if cfg!(unix) => format!("~/{}", rest.display()),
            _ => file.display().to_string(),
        }
    }

    /// Puts `entry` in the place of `id`'s in `herd`'s file, or at its end,
    /// or takes `id`'s out. Read afresh, as an agent may be working through it.
    fn rewrite(&self, herd: &str, id: &str, entry: Option<String>) -> Result<()> {
        let file = self.file(herd);
        let text = read(&file)?;
        let mut entries = entries(text.as_deref().unwrap_or_default());
        let heading = format!("{ENTRY}{id}");
        let at = (entries.iter()).position(|e| e.lines().next() == Some(heading.as_str()));
        match (at, entry) {
            (Some(at), Some(entry)) => entries[at] = entry,
            (None, Some(entry)) => entries.push(entry),
            (Some(at), None) => drop(entries.remove(at)),
            (None, None) => return Ok(()),
        }
        if entries.is_empty() {
            return std::fs::remove_file(&file)
                .with_context(|| format!("remove {}", file.display()));
        }
        let text = format!("{}\n{}\n", instructions(herd), entries.join("\n\n"));
        crate::serve::write_private(&file, &text)
    }
}

/// `file`'s text, none when there is no such file.
fn read(file: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(Some(text.replace("\r\n", "\n"))),
        Err(e) if [io::ErrorKind::NotFound, io::ErrorKind::NotADirectory].contains(&e.kind()) => {
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("read {}", file.display())),
    }
}

/// The entries of a saved file, without the instructions above them.
fn entries(text: &str) -> Vec<String> {
    let mut entries: Vec<String> = vec![];
    for line in text.lines() {
        if line.starts_with(ENTRY) {
            entries.push(line.to_string());
        } else if let Some(entry) = entries.last_mut() {
            entry.push('\n');
            entry.push_str(line);
        }
    }
    for entry in &mut entries {
        entry.truncate(entry.trim_end().len());
    }
    entries
}

fn instructions(herd: &str) -> String {
    format!(
        "# Changes to place in herd {herd}\n\
         \n\
         `loopherd herd upgrade` couldn't place these without guessing. To the agent placing them:\n\
         \n\
         - Keep the human's own wording; fit each change into what is there.\n\
         - Put repo docs on a branch with a pull request, by that repo's own rules.\n\
         - Before changing a herd file or a prompt, show the human a diff and wait for their yes:\n  \
           these include what a lead may do alone.\n\
         - Afterwards check the herd with `loopherd herds`.\n\
         - Remove each entry once it is placed or turned down, and delete this file when none is left.\n"
    )
}

fn entry(herd: &str, migration: &Migration, left: &[&Leftover], note: &str) -> String {
    let restart = match migration.lead_reads_at_start || left.iter().any(|l| l.for_lead) {
        true => format!(
            "If lead-{herd} is running, restart or revive it once this is placed: it reads this \
             only when it starts."
        ),
        false => "No running lead needs a restart or revive for this.".to_string(),
    };
    let mut entry = format!("{ENTRY}{}\n\n{}\n\n", migration.id, migration.explanation);
    if !note.is_empty() {
        entry.push_str(&format!("{note}\n\n"));
    }
    entry.push_str(&restart);
    for left in left {
        let fence = fence(&left.text);
        entry.push_str(&format!(
            "\n\n- Where: {}\n- Why it wasn't placed: {}\n\n{fence}text\n{}\n{fence}",
            one_line(&left.place),
            one_line(&left.why),
            left.text.trim_end_matches('\n'),
        ));
    }
    entry
}

/// A code fence longer than any run of backticks in `text`.
fn fence(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

/// An error's text may span lines.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn changes(n: usize) -> String {
    match n {
        1 => "1 change".to_string(),
        n => format!("{n} changes"),
    }
}

fn ids<'i>(ids: impl Iterator<Item = &'i &'static str>) -> String {
    ids.copied().collect::<Vec<_>>().join(", ")
}

/// The prompt to paste, wrapped, with no file's path broken.
fn prompt(files: &[String]) -> Vec<String> {
    let mut words: Vec<String> = vec![];
    let mut say = |text: &str| words.extend(text.split(' ').map(String::from));
    say("Spawn an agent to place the loopherd changes listed in");
    for (n, file) in files.iter().enumerate() {
        match files.len() - n {
            1 => words.push(format!("{file}.")),
            2 => words.extend([file.clone(), "and".to_string()]),
            _ => words.push(format!("{file},")),
        }
    }
    let mut say = |text: &str| words.extend(text.split(' ').map(String::from));
    say("Keep my own wording. Put repo docs in a PR, and show me a diff before");
    say("changing any herd settings or prompts.");

    let mut lines: Vec<String> = vec![];
    for word in words {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= PROMPT_WIDTH => {
                line.push(' ');
                line.push_str(&word);
            }
            _ => lines.push(word),
        }
    }
    lines
}

// The path shows from `~` only on Unix.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_block_names_a_file_in_the_home_from_its_tilde() {
        let mut paths = Paths::under(Path::new("/home/me/.local/state/loopherd"));
        paths.env = |name| (name == "LANG").then(|| "en_US.UTF-8".into());
        let mut leftovers = Leftovers::new(&paths);
        leftovers.herd("my-herd").saved = BTreeSet::from(["one", "two"]);

        let mut out = vec![];
        leftovers.tell(&mut out).unwrap();

        let want = "
── 2 changes need a hand ────────────────────────────
  Paste this to your shepherd:

  Spawn an agent to place the loopherd changes listed in
  ~/.local/state/loopherd/upgrades/my-herd.md. Keep my own
  wording. Put repo docs in a PR, and show me a diff before
  changing any herd settings or prompts.
";
        assert_eq!(String::from_utf8(out).unwrap(), want);
    }
}
