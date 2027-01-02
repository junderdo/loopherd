//! What a joined machine's answer to another machine's request may name (D508).
//!
//! The answer goes in a followed herd's log, which every reader of that herd
//! sees, so it holds [`CUT`] for the name of a private herd or its member.
//! Such a name may be a word of loopherd's own messages, which are public, so
//! a name is cut only where a message puts one: code that names another
//! member or herd passes it through [`member`] or [`herd`], a path it didn't
//! choose through [`path()`], and another program's output through [`quoted`].
//! Outside [`answering`] each gives back what it was given. Under these,
//! [`Answer::told`] cuts what a message forgot to mark, where the name can't
//! be a word of loopherd's own.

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

/// What [`worktree_path`] adds to a repo's name for its worktrees' folder.
const WORKTREES: &str = "-worktrees";

thread_local! {
    /// The answer this thread is making, if any.
    static ANSWERING: RefCell<Option<Rc<Answer>>> = const { RefCell::new(None) };
}

/// An answer in the making, and what tells which names it may not hold.
pub struct Answer {
    authority: EmbeddedAuthority,
    place: Place,
    /// Folders whose names are no secret: this machine's state and config
    /// folders, and the repos its shared herds' files name.
    folders: Vec<PathBuf>,
    /// Paths of its own that its messages name with no mark: the herds' repos
    /// here and Claude's folders.
    own: Vec<PathBuf>,
    /// What the request's sender typed: a name in it stays, as cutting it
    /// would tell the sender that it is a private one.
    typed: Vec<String>,
    /// What [`public`] was given.
    public: RefCell<Vec<String>>,
    /// The names [`own_member`] was given.
    own_members: RefCell<BTreeSet<String>>,
    /// What [`starting_in`] was given, while it runs.
    starting: RefCell<Option<PathBuf>>,
}

/// The names an answer may not hold, and the paths that tell where they stand.
#[derive(Default)]
struct Names {
    members: BTreeSet<String>,
    herds: BTreeSet<String>,
    /// Private members' worktrees.
    worktrees: BTreeSet<PathBuf>,
    /// Private herds' files, and this machine's own paths.
    files: BTreeSet<PathBuf>,
    /// Folders whose names the herd's readers know, or are loopherd's own.
    public: Vec<PathBuf>,
    /// Names the readers know from elsewhere, so only a mark saying whose
    /// one is cuts it, not a path or another program's words that hold it.
    known: BTreeSet<String>,
}

impl Answer {
    pub fn new(
        authority: &EmbeddedAuthority,
        place: &Place,
        folders: Vec<PathBuf>,
        own: Vec<PathBuf>,
        typed: Vec<String>,
    ) -> Self {
        Answer {
            authority: authority.clone(),
            place: place.clone(),
            folders,
            own,
            typed,
            public: RefCell::default(),
            own_members: RefCell::default(),
            starting: RefCell::default(),
        }
    }

    /// Read anew each time, as a private member may start while a request
    /// runs. `None` when the ledger can't be read.
    fn names(&self) -> Option<Names> {
        let entries = self.authority.with_own_members().ledger().entries().ok()?;
        let mut names = Names {
            herds: self.place.private_herds().into_iter().collect(),
            public: self.folders.clone(),
            ..Names::default()
        };
        let mut followed: Vec<PathBuf> = self.starting.borrow().iter().cloned().collect();
        for record in entries.values() {
            for run in std::iter::once(record).chain(&record.earlier) {
                if self.place.is_private_member(run) {
                    names.herds.extend(run.herd.clone());
                    let real = run.worktree.as_deref().map(with_real_parent);
                    names
                        .worktrees
                        .extend(run.worktree.clone().into_iter().chain(real));
                } else {
                    // Of every followed herd, not only the one answered: all
                    // are one authority's, and everyone on its account reads
                    // them all. Were readers to differ by herd, only the
                    // answered herd's would count.
                    let beside = worktree_path(&run.repo, "x");
                    names.public.push(run.repo.clone());
                    names.public.extend(beside.parent().map(Path::to_path_buf));
                    // The herd's log has its whole record.
                    names.public.extend(run.socket.clone());
                    names.public.extend(run.claude_config_dir.clone());
                    followed.extend(run.worktree.clone());
                }
            }
            // A followed herd's member of the same name, on any machine, is in its log already.
            let elsewhere = self.authority.ledger().held_elsewhere(&record.name);
            if self.place.is_private_member(record) && elsewhere.is_none() {
                names.members.insert(record.name.clone());
            }
        }
        // A lead whose record is gone may have left its files, which name it.
        for herd in &names.herds {
            if let Ok(lead) = crate::lead::lead_name(herd)
                && !entries.contains_key(&lead)
                && self.authority.ledger().held_elsewhere(&lead).is_none()
            {
                names.members.insert(lead);
            }
        }
        followed.retain(|worktree| !names.worktrees.contains(worktree));
        names.public.extend(followed);
        names.files = (names.herds.iter())
            .map(|herd| self.place.defined_in(herd))
            .chain(self.own.clone())
            .chain(self.own.iter().map(|path| with_real_parent(path)))
            .filter(|file| file.is_absolute())
            .collect();
        let unasked = |name: &String| !self.typed.iter().any(|typed| holds(typed, name));
        names.members.retain(unasked);
        names.herds.retain(unasked);
        names.known = self.known();
        let own = self.own_members.borrow();
        names.members.retain(|name| !own.contains(name));
        names.known.extend(own.iter().cloned());
        Some(names)
    }

    /// `said`, made while [`answering`], with each private name cut from a
    /// path that is a private member's worktree, a private herd's file or one
    /// of this machine's own, and each [`coined`] one cut wherever it stands,
    /// whoever's message it is in.
    ///
    /// A coined name stays where the herd's readers have it from elsewhere:
    /// one a herd they follow, its member or a host has too, or one in what
    /// [`public`] was given.
    pub fn told(&self, said: &str) -> String {
        let Some(names) = self.names() else {
            return "what this machine said is left out, as it can't read its ledger to tell \
                    which names in it are private"
                .into();
        };
        let mut paths: Vec<&PathBuf> = names.worktrees.iter().chain(&names.files).collect();
        // A folder's cut would hide the longer paths in it from theirs.
        paths.sort_by_key(|path| std::cmp::Reverse(path.as_os_str().len()));
        let said = paths.into_iter().fold(said.to_string(), |said, path| {
            let cut = names.path(path).display().to_string();
            replaced(&said, &path.display().to_string(), &cut)
        });
        let public = self.public.borrow();
        let secret = |name: &&String| coined(name) && !public.iter().any(|text| holds(text, name));
        names.cut(&said, names.all().filter(secret))
    }

    /// The names of the herds that aren't private, their members and the hosts.
    fn known(&self) -> BTreeSet<String> {
        let own = self.authority.with_own_members();
        let mut known: BTreeSet<String> = self.place.followed_herds().into_iter().collect();
        known.extend(self.place.own_herds());
        known.retain(|herd| !self.place.is_private(herd));
        known.extend(own.ledger().host().map(str::to_string));
        // Another machine's record shows over this one's of the same name.
        for ledger in [self.authority.ledger(), own.ledger()] {
            for record in ledger.entries().unwrap_or_default().into_values() {
                if !self.place.is_private_member(&record) {
                    known.extend(
                        [record.name]
                            .into_iter()
                            .chain(record.herd)
                            .chain(record.host),
                    );
                }
            }
        }
        known
    }
}

impl Names {
    /// Every private name but the known ones.
    fn all(&self) -> impl Iterator<Item = &String> {
        let names = self.members.union(&self.herds);
        names.filter(|name| !self.known.contains(*name))
    }

    /// `path` with each private name in a folder's or file's name cut, but
    /// for the folders a public folder's path holds too.
    fn path(&self, path: &Path) -> PathBuf {
        let shared = |public: &PathBuf| {
            let both = path.components().zip(public.components());
            both.take_while(|(a, b)| a == b).count()
        };
        let known = self.public.iter().map(shared).max().unwrap_or(0);
        let cut = |(at, part): (usize, Component)| match part {
            Component::Normal(name) if at >= known => {
                let name = name.to_string_lossy();
                // The folder loopherd keeps a repo's worktrees in.
                let (stem, rest) = match name.strip_suffix(WORKTREES) {
                    Some(stem) => (stem, WORKTREES),
                    None => (&*name, ""),
                };
                PathBuf::from(cut_words(stem, &[], self.all()) + rest)
            }
            part => PathBuf::from(part.as_os_str()),
        };
        path.components().enumerate().map(cut).collect()
    }

    /// `text` with each of `private` cut wherever it stands whole, but in the
    /// path of a public folder or of one that holds it.
    fn cut<'a>(&'a self, text: &str, private: impl Iterator<Item = &'a String>) -> String {
        let public: BTreeSet<String> = (self.public.iter())
            .flat_map(|public| public.ancestors())
            .filter(|path| path.file_name().is_some())
            .map(|path| path.display().to_string())
            .collect();
        cut_words(text, &public.iter().collect::<Vec<_>>(), private)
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

/// Tells the answer in the making that `text` is no secret, being the
/// herd's own or in its log, so a coined name in it stays wherever no mark cuts it.
pub fn public(text: &str) {
    ANSWERING.with_borrow(|answering| {
        if let Some(answer) = answering {
            answer.public.borrow_mut().push(text.to_string());
        }
    });
}

/// Tells the answer in the making that `name` is the member of the request's
/// herd it is about, whoever had that name here before.
pub fn own_member(name: &str) {
    ANSWERING.with_borrow(|answering| {
        if let Some(answer) = answering {
            answer.own_members.borrow_mut().insert(name.to_string());
        }
    });
}

/// Runs `run`, which words what to say of a member of the request's herd once
/// it has started in `worktree`. The herd's log then has its record, so the
/// worktree's path is no secret, though the ledger doesn't hold it yet.
pub fn starting_in<T>(worktree: &Path, run: impl FnOnce() -> T) -> T {
    let Some(answer) = ANSWERING.with_borrow(Clone::clone) else {
        return run();
    };
    answer.starting.replace(Some(worktree.to_path_buf()));
    let ran = run();
    answer.starting.take();
    ran
}

/// Who holds a lock: `<herd>/<member>` as loopherd records it, else the name
/// another program gave.
pub fn holder(holder: &str) -> Cow<'_, str> {
    let Some(answer) = ANSWERING.with_borrow(Clone::clone) else {
        return holder.into();
    };
    match holder.split_once('/') {
        // A private herd's member may have left the ledger, so its herd tells.
        Some((herd, _)) if crate::herd_log::is_name(herd) => match answer.place.is_private(herd) {
            true => CUT.into(),
            false => {
                public(holder);
                holder.into()
            }
        },
        _ => quoted(holder),
    }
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
    shown(text, |names| Some(names.cut(text, names.all())))
}

/// A command's `args` as a message shows it: in an answer only the first
/// `words`, which loopherd chose, as the rest may hold a path, a branch or a
/// setting and nothing tells which.
pub fn command(args: &[&str], words: usize) -> String {
    let shown = match is_answering() {
        true => &args[..words.min(args.len())],
        false => args,
    };
    shown.join(" ")
}

/// [`quoted`] for the bytes a program printed, trimmed.
pub fn output(bytes: &[u8]) -> String {
    quoted(String::from_utf8_lossy(bytes).trim()).into_owned()
}

/// Whether `name` can't be a word of loopherd's own messages, which hold no
/// word with a digit in it but herdr's IDs, such as `w9`.
fn coined(name: &str) -> bool {
    let letters = name.chars().take_while(char::is_ascii_alphabetic).count();
    letters > 1 && name.contains(|c: char| c.is_ascii_digit())
}

/// `text` with each of `private` cut wherever it stands whole, but in a part
/// that is one of `kept` or was cut before. All are cut in one pass, as a
/// second would cut a herd called `private` out of the first one's cuts.
fn cut_words<'a>(
    text: &str,
    kept: &[&String],
    private: impl Iterator<Item = &'a String>,
) -> String {
    let whole = |part: &str| {
        let ends = |at: usize| at + part.len();
        places(text, part)
            .map(|at| (at, ends(at)))
            .collect::<Vec<_>>()
    };
    let cuts = text.match_indices(CUT).map(|(at, _)| (at, at + CUT.len()));
    let kept = cuts.chain(kept.iter().flat_map(|part| whole(part)));
    let mut parts: Vec<(usize, usize, bool)> = (kept.map(|(at, end)| (at, end, false)))
        .chain(private.flat_map(|name| whole(name).into_iter().map(|(at, end)| (at, end, true))))
        .collect();
    // Of the parts that start in one place, the longest first.
    parts.sort_by_key(|(at, end, _)| (*at, std::cmp::Reverse(*end)));
    let (mut out, mut done) = (String::new(), 0);
    for (at, end, private) in parts {
        if at < done {
            continue;
        }
        out += &text[done..at];
        out += if private { CUT } else { &text[at..end] };
        done = end;
    }
    out + &text[done..]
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
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    /// An answer on a machine that follows alpha, whose member pr-9 works in
    /// `/r-worktrees/pr-9`, and has a private herd `herd`, whose member
    /// `member` works in `/r-worktrees/<member>`, to a sender who typed `typed`.
    pub(crate) fn answer(root: &Path, herd: &str, member: &str, typed: &str) -> Rc<Answer> {
        let (state, config) = (root.join("state"), root.join("config"));
        std::fs::create_dir_all(config.join("herds")).unwrap();
        let file = config.join(format!("herds/{herd}.toml"));
        std::fs::write(file, "repo = \"/r\"\n").unwrap();
        let place = Place::of(&state, &config, Some(&[3; 32]));
        let synced = json!({"cursor": 1, "state": {"herd": {"definition": "repo = \"/r\"\n"}, "ledger": {}}});
        place
            .save("alpha", &serde_json::from_value(synced).unwrap())
            .unwrap();
        let mut authority = EmbeddedAuthority::new(&state, Some(&config));
        for (name, herd) in [("pr-9", "alpha"), (member, herd)] {
            let record = json!({
                "name": name, "pane_id": "w9:p9", "session_id": null, "repo": "/r",
                "worktree": format!("/r-worktrees/{name}"), "workspace": "w9", "prompt": null,
                "prompt_sent": true, "created": "2026-12-19T00:00:00Z", "herd": herd,
            });
            let record = serde_json::from_value(record).unwrap();
            authority.ledger_mut().record(record).unwrap();
        }
        let typed = vec![typed.to_string()];
        let own = vec![
            "/srv/machine/app".into(),
            "/srv/machine/app-worktrees".into(),
        ];
        Rc::new(Answer::new(
            &authority,
            &place,
            vec![state.clone(), config.clone()],
            own,
            typed,
        ))
    }

    fn answer_of_machine(root: &Path, typed: &str) -> Rc<Answer> {
        answer(root, "machine", "name", typed)
    }

    #[test]
    fn only_a_private_names_own_place_is_cut_and_anothers_output_word_by_word() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer_of_machine(root.path(), "rebase");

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

    // Windows calls none of these paths absolute.
    #[cfg(unix)]
    #[test]
    fn a_machines_own_path_is_cut_whoever_names_it_and_so_is_a_longer_one_in_it() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer_of_machine(root.path(), "");
        let mut authority = answer.authority.clone();
        let mut record = authority.ledger().entries().unwrap()["name"].clone();
        record.worktree = Some("/srv/machine/app-worktrees/name".into());
        authority.ledger_mut().record(record).unwrap();

        assert_eq!(
            answer.told("this machine's /srv/machine/app-worktrees/name isn't /srv/machine/app/x"),
            "this machine's /srv/[private]/app-worktrees/[private] isn't /srv/[private]/app/x"
        );
    }

    #[test]
    fn a_command_shows_only_its_own_words_in_an_answer() {
        let root = tempfile::tempdir().unwrap();
        let args = ["clone", "-c", "core.sshCommand=ssh -i /home/me/machine"];

        assert_eq!(command(&args, 1), args.join(" "));
        assert_eq!(
            answering(&answer_of_machine(root.path(), ""), || command(&args, 1)),
            "clone"
        );
    }

    #[test]
    fn a_name_the_sender_typed_stays() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer_of_machine(root.path(), "tell the machine");

        let said = answering(&answer, || [herd("machine"), member("name")].join(" "));

        assert_eq!(said, "machine [private]");
    }

    #[test]
    fn an_answer_says_nothing_when_the_ledger_cant_be_read() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer_of_machine(root.path(), "");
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
        let answer = answer_of_machine(root.path(), "");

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
            (
                "/srv/loopherd.git/old my-1.d",
                "/srv/[private].git/old [private].d",
            ),
            ("/srv/loopherd-worktrees/x", "/srv/[private]-worktrees/x"),
        ] {
            assert_eq!(names.path(Path::new(path)), Path::new(cut));
        }
    }

    #[test]
    fn a_quote_keeps_a_public_folders_path_and_cuts_a_herd_called_private_once() {
        let names = Names {
            herds: ["loopherd".to_string(), "private".to_string()].into(),
            members: ["my-1".to_string()].into(),
            public: vec!["/home/loopherd/loopherd".into()],
            ..Names::default()
        };
        assert_eq!(
            names.cut(
                "fatal: '/home/loopherd/loopherd/x' and /home/loopherd/my-1: [private] loopherd, \
                 private",
                names.all()
            ),
            "fatal: '/home/loopherd/loopherd/x' and /home/loopherd/[private]: [private] \
             [private], [private]"
        );
    }

    #[test]
    fn a_finished_answer_holds_no_unmarked_name_that_cant_be_loopherds_own_word() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer_of_machine(root.path(), "");
        let mut authority = answer.authority.clone();
        for name in ["lh-2111", "w9"] {
            let mut record = authority.ledger().entries().unwrap()["name"].clone();
            record.name = name.into();
            authority.ledger_mut().record(record).unwrap();
        }

        assert_eq!(
            answer.told("this machine's name: lh-2111 in pane w9:p9, not lh-21110"),
            "this machine's name: [private] in pane w9:p9, not lh-21110"
        );
    }

    #[test]
    fn a_finished_answer_keeps_what_its_readers_know_from_elsewhere() {
        let root = tempfile::tempdir().unwrap();
        let mut answer = answer(root.path(), "pr-9", "alpha-2", "");
        let place = answer.place.clone();
        let synced = json!({"cursor": 1, "state": {"herd": {"definition": ""}, "ledger": {}}});
        let synced = serde_json::from_value(synced).unwrap();

        // pr-9 is alpha's member too.
        assert_eq!(answer.told("pr-9 and alpha-2"), "pr-9 and [private]");
        assert_eq!(
            answering(&answer, || herd("pr-9").into_owned()),
            "[private]"
        );
        place.save("alpha-2", &synced).unwrap();
        assert_eq!(answer.told("pr-9 and alpha-2"), "pr-9 and alpha-2");

        answer = super::tests::answer(root.path(), "lh-7", "lh-8", "");
        let said = answering(&answer, || {
            public("see lh-7");
            format!("lh-7 and lh-8, in {}", herd("lh-7"))
        });
        assert_eq!(answer.told(&said), "lh-7 and [private], in [private]");
    }

    #[test]
    fn a_locks_holder_is_cut_by_its_herd_even_once_it_left_the_ledger() {
        let root = tempfile::tempdir().unwrap();
        let answer = answer_of_machine(root.path(), "");

        let said = answering(&answer, || {
            ["machine/left", "gone/left", "alpha/pr-9", "machine user"]
                .map(|by| holder(by).into_owned())
        });

        assert_eq!(said, [CUT, CUT, "alpha/pr-9", "[private] user"]);
        assert_eq!(holder("machine/left"), "machine/left");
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
