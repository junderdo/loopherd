//! What a joined machine's answer to another machine's request may name (D508).
//!
//! The answer goes in a followed herd's log, which every reader of that herd
//! sees, so it holds [`CUT`] for the name of a private herd or its member.
//! Such a name may be a word of loopherd's own messages, which are public, so
//! a name is cut only where a message puts one: code that names another
//! member or herd passes it through [`member`] or [`herd`], a path it didn't
//! choose through [`path()`], and another program's output through [`quoted`].
//! Outside [`answering`] each gives back what it was given.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use crate::authority::{Authority, EmbeddedAuthority};
use crate::joined::Place;
use crate::worktree::{with_real_parent, worktree_path};

/// What stands for a private name.
const CUT: &str = "[private]";

thread_local! {
    /// The answer this thread is making, if any.
    static ANSWERING: RefCell<Option<Rc<Answer>>> = const { RefCell::new(None) };
}

/// An answer in the making, and what tells which names it may not hold.
pub struct Answer {
    authority: EmbeddedAuthority,
    place: Place,
    /// This machine's state and config folders, whose layout is no secret.
    folders: [PathBuf; 2],
    /// What the request's sender typed: a name in it stays, as cutting it
    /// would tell the sender that it is a private one.
    typed: Vec<String>,
}

/// The names an answer may not hold, and the paths that tell where they stand.
#[derive(Default)]
struct Names {
    members: BTreeSet<String>,
    herds: BTreeSet<String>,
    /// Private members' worktrees.
    worktrees: BTreeSet<PathBuf>,
    /// Private herds' files.
    files: BTreeSet<PathBuf>,
    /// Folders whose names the herd's readers know, or are loopherd's own.
    public: Vec<PathBuf>,
}

impl Answer {
    pub fn new(
        authority: &EmbeddedAuthority,
        place: &Place,
        folders: [&Path; 2],
        typed: Vec<String>,
    ) -> Self {
        Answer {
            authority: authority.clone(),
            place: place.clone(),
            folders: folders.map(Path::to_path_buf),
            typed,
        }
    }

    /// Read anew each time, as a private member may start while a request
    /// runs. `None` when the ledger can't be read.
    fn names(&self) -> Option<Names> {
        let entries = self.authority.with_own_members().ledger().entries().ok()?;
        let mut names = Names {
            herds: self.place.private_herds().into_iter().collect(),
            public: self.folders.to_vec(),
            ..Names::default()
        };
        let mut followed = vec![];
        for record in entries.values() {
            for run in std::iter::once(record).chain(&record.earlier) {
                if self.place.is_private_member(run) {
                    names.herds.extend(run.herd.clone());
                    let real = run.worktree.as_deref().map(with_real_parent);
                    names
                        .worktrees
                        .extend(run.worktree.clone().into_iter().chain(real));
                } else {
                    let beside = worktree_path(&run.repo, "x");
                    names.public.push(run.repo.clone());
                    names.public.extend(beside.parent().map(Path::to_path_buf));
                    followed.extend(run.worktree.clone());
                }
            }
            // A followed herd's member of the same name, on any machine, is in its log already.
            let elsewhere = self.authority.ledger().held_elsewhere(&record.name);
            if self.place.is_private_member(record) && elsewhere.is_none() {
                names.members.insert(record.name.clone());
            }
        }
        followed.retain(|worktree| !names.worktrees.contains(worktree));
        names.public.extend(followed);
        names.files = (names.herds.iter())
            .map(|herd| self.place.defined_in(herd))
            .filter(|file| file.is_absolute())
            .collect();
        let unasked = |name: &String| !self.typed.iter().any(|typed| holds(typed, name));
        names.members.retain(unasked);
        names.herds.retain(unasked);
        Some(names)
    }

    /// `said`, made while [`answering`], with each private name cut from a
    /// path that is a private member's worktree or herd file, whoever's
    /// message it stands in.
    pub fn told(&self, said: &str) -> String {
        let Some(names) = self.names() else {
            return "what this machine said is left out, as it can't read its ledger to tell \
                    which names in it are private"
                .into();
        };
        let paths = names.worktrees.iter().chain(&names.files);
        paths.fold(said.to_string(), |said, path| {
            let cut = names.path(path).display().to_string();
            replaced(&said, &path.display().to_string(), &cut)
        })
    }
}

impl Names {
    fn all(&self) -> impl Iterator<Item = &String> {
        self.members.union(&self.herds)
    }

    /// `path` with each folder or file of it named for a private herd or
    /// member cut, but for those a public folder's path holds too.
    fn path(&self, path: &Path) -> PathBuf {
        let shared = |public: &PathBuf| {
            let both = path.components().zip(public.components());
            both.take_while(|(a, b)| a == b).count()
        };
        let known = self.public.iter().map(shared).max().unwrap_or(0);
        let cut = |(at, part): (usize, Component)| match part {
            Component::Normal(name) if at >= known => {
                let name = name.to_string_lossy();
                let stem = name.strip_suffix(".toml").unwrap_or(&name);
                match self.all().any(|private| private == stem) {
                    true => PathBuf::from(format!("{CUT}{}", &name[stem.len()..])),
                    false => PathBuf::from(&*name),
                }
            }
            part => PathBuf::from(part.as_os_str()),
        };
        path.components().enumerate().map(cut).collect()
    }
}

/// Runs `run`, whose words go in `answer`, cutting the names it puts there.
pub fn answering<T>(answer: &Rc<Answer>, run: impl FnOnce() -> T) -> T {
    /// Ends the answer even when `run` panics.
    struct Ended;
    impl Drop for Ended {
        fn drop(&mut self) {
            ANSWERING.set(None);
        }
    }
    ANSWERING.set(Some(answer.clone()));
    let _ended = Ended;
    run()
}

/// `given`, or as `cut` makes it while an answer is in the making. `None` of
/// the names means they can't be told, so nothing given may show.
fn shown<'a>(given: &'a str, cut: impl FnOnce(&Names) -> Option<String>) -> Cow<'a, str> {
    let Some(answer) = ANSWERING.with_borrow(Clone::clone) else {
        return given.into();
    };
    match answer.names() {
        Some(names) => cut(&names).map_or(given.into(), Cow::from),
        None => CUT.into(),
    }
}

/// Whether an answer to another machine is in the making.
pub fn is_answering() -> bool {
    ANSWERING.with_borrow(Option::is_some)
}

/// The name of a member other than the one a message is about.
pub fn member(name: &str) -> Cow<'_, str> {
    shown(name, |names| {
        names.members.contains(name).then(|| CUT.into())
    })
}

/// The name of a herd other than the one a message is about.
pub fn herd(name: &str) -> Cow<'_, str> {
    shown(name, |names| names.herds.contains(name).then(|| CUT.into()))
}

/// A path that isn't the one a message is about, such as a pane's folder.
pub fn path(path: &Path) -> String {
    let given = path.display().to_string();
    shown(&given, |names| Some(names.path(path).display().to_string())).into_owned()
}

/// What another program printed or named, cut word by word, as nothing tells
/// a name there from the same word.
pub fn quoted(text: &str) -> Cow<'_, str> {
    shown(text, |names| {
        let cut = |said: String, name: &String| replaced(&said, name, CUT);
        Some(names.all().fold(text.to_string(), cut))
    })
}

/// [`quoted`] for the bytes a program printed, trimmed.
pub fn output(bytes: &[u8]) -> String {
    quoted(String::from_utf8_lossy(bytes).trim()).into_owned()
}

/// Where `name` stands whole in `text`, not as part of a longer name.
fn places<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    let in_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let at = text.match_indices(name).map(|(at, _)| at);
    at.filter(move |at| {
        !text[..*at].ends_with(in_name) && !text[at + name.len()..].starts_with(in_name)
    })
}

fn holds(text: &str, name: &str) -> bool {
    places(text, name).next().is_some()
}

/// `text` with `new` wherever `name` stands whole.
fn replaced(text: &str, name: &str, new: &str) -> String {
    let (mut out, mut kept) = (String::new(), 0);
    for at in places(text, name) {
        out += &text[kept..at];
        out += new;
        kept = at + name.len();
    }
    out + &text[kept..]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// An answer on a machine that follows alpha, whose member pr-9 works in
    /// `/r-worktrees/pr-9`, and has a private herd `machine`, whose member
    /// `name` works in `/r-worktrees/name`, to a sender who typed `typed`.
    fn answer(root: &Path, typed: &str) -> Rc<Answer> {
        let (state, config) = (root.join("state"), root.join("config"));
        std::fs::create_dir_all(config.join("herds")).unwrap();
        std::fs::write(config.join("herds/machine.toml"), "repo = \"/r\"\n").unwrap();
        let place = Place::of(&state, &config, Some(&[3; 32]));
        let synced = json!({"cursor": 1, "state": {"herd": {"definition": "repo = \"/r\"\n"}, "ledger": {}}});
        place
            .save("alpha", &serde_json::from_value(synced).unwrap())
            .unwrap();
        let mut authority = EmbeddedAuthority::new(&state, Some(&config));
        for (name, herd) in [("pr-9", "alpha"), ("name", "machine")] {
            let record = json!({
                "name": name, "pane_id": "w9:p9", "session_id": null, "repo": "/r",
                "worktree": format!("/r-worktrees/{name}"), "workspace": "w9", "prompt": null,
                "prompt_sent": true, "created": "2026-12-19T00:00:00Z", "herd": herd,
            });
            let record = serde_json::from_value(record).unwrap();
            authority.ledger_mut().record(record).unwrap();
        }
        let typed = vec![typed.to_string()];
        Rc::new(Answer::new(&authority, &place, [&state, &config], typed))
    }

    #[test]
    fn only_a_private_names_own_place_is_cut_and_anothers_output_word_by_word() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer(root.path(), "rebase");

        let said = answering(&answer, || {
            format!(
                "this machine needs a name: {} of herd {}, {} of herd {}; kept \
                 /r-worktrees/name; in {}; git: {}; {}",
                member("name"),
                herd("machine"),
                member("pr-9"),
                herd("alpha"),
                path(Path::new("/srv/machine/pr-9")),
                output(b"fatal: no name on this machine-2\n"),
                output(b"machine: denied"),
            )
        });

        assert_eq!(
            answer.told(&said).replace('\\', "/"),
            "this machine needs a name: [private] of herd [private], pr-9 of herd alpha; kept \
             /r-worktrees/[private]; in /srv/[private]/pr-9; git: fatal: no [private] on this \
             machine-2; [private]: denied"
        );
    }

    #[test]
    fn a_name_the_sender_typed_stays() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer(root.path(), "tell the machine");

        let said = answering(&answer, || [herd("machine"), member("name")].join(" "));

        assert_eq!(said, "machine [private]");
    }

    #[test]
    fn an_answer_says_nothing_when_the_ledger_cant_be_read() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer(root.path(), "");
        std::fs::write(root.path().join("state/ledger.json"), "not json").unwrap();

        let said = answering(&answer, || member("pr-9").into_owned());

        assert_eq!(said, CUT);
        assert!(
            answer
                .told("name")
                .starts_with("what this machine said is left out")
        );
    }

    #[test]
    fn a_panic_ends_the_answer() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer(root.path(), "");

        let run = || answering(&answer, || panic!("half run"));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));

        assert!(panicked.is_err());
        assert!(!is_answering());
        assert_eq!(member("name"), "name");
    }

    #[test]
    fn a_name_is_cut_out_whole_and_left_in_a_longer_one() {
        let said = "pane belongs to my-1; kept /r-worktrees/my-1, my-10 and x-my-1 (my-1)";
        assert_eq!(
            replaced(said, "my-1", CUT),
            "pane belongs to [private]; kept /r-worktrees/[private], my-10 and x-my-1 ([private])"
        );
    }

    #[test]
    fn a_path_keeps_what_a_public_folder_shares_with_it() {
        let names = Names {
            herds: ["loopherd".to_string()].into(),
            members: ["my-1".to_string()].into(),
            public: vec!["/home/loopherd/loopherd".into()],
            ..Names::default()
        };
        for (path, cut) in [
            ("/home/loopherd/loopherd/src", "/home/loopherd/loopherd/src"),
            ("/home/loopherd/my-1/x", "/home/loopherd/[private]/x"),
            ("/srv/loopherd/my-10", "/srv/[private]/my-10"),
            ("/srv/loopherd.toml", "/srv/[private].toml"),
        ] {
            assert_eq!(names.path(Path::new(path)), Path::new(cut));
        }
    }

    #[test]
    fn outside_an_answer_everything_is_shown() {
        assert_eq!(member("my-1"), "my-1");
        assert_eq!(herd("topsecret"), "topsecret");
        assert_eq!(quoted("fatal: my-1"), "fatal: my-1");
        assert_eq!(
            path(Path::new("/r/my-1")),
            Path::new("/r/my-1").display().to_string()
        );
    }
}
