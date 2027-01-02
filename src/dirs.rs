//! Where loopherd and Claude Code keep their files on this OS, read from
//! environment variables through `var`, which counts an empty one as unset.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The variable naming the human's home: `HOME`, or `USERPROFILE` on Windows,
/// where Claude Code takes its home from too.
pub const HOME: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

/// This process's environment, as the functions here read it.
pub fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// The human's home, from [`HOME`].
pub fn home(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    set(&var, HOME).map(PathBuf::from)
}

/// loopherd's config dir: `$LOOPHERD_CONFIG_DIR`, else
/// `$XDG_CONFIG_HOME/loopherd`, else `~/.config/loopherd`, or
/// `%APPDATA%\loopherd` on Windows.
pub fn config(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(dir) = set(&var, "LOOPHERD_CONFIG_DIR") {
        return Some(dir.into());
    }
    let base = match set(&var, "XDG_CONFIG_HOME") {
        Some(xdg) => PathBuf::from(xdg),
        None if cfg!(windows) => set(&var, "APPDATA")?.into(),
        None => home(&var)?.join(".config"),
    };
    Some(base.join("loopherd"))
}

/// loopherd's state dir: `$XDG_STATE_HOME/loopherd`, else
/// `~/.local/state/loopherd`, or `%LOCALAPPDATA%\loopherd` on Windows.
pub fn state(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let base = match set(&var, "XDG_STATE_HOME") {
        Some(xdg) => PathBuf::from(xdg),
        None if cfg!(windows) => set(&var, "LOCALAPPDATA")?.into(),
        None => home(&var)?.join(".local/state"),
    };
    Some(base.join("loopherd"))
}

/// Claude Code's config dir: `$CLAUDE_CONFIG_DIR`, else `.claude` in the home.
pub fn claude(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    match set(&var, "CLAUDE_CONFIG_DIR") {
        Some(dir) => Some(dir.into()),
        None => Some(home(&var)?.join(".claude")),
    }
}

/// Where to run a command that has no dir of its own: the human's home, else
/// the filesystem root. Unlike the current dir, neither is a worktree or clone
/// that a retire can delete.
pub fn lasting(var: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    home(var)
        .filter(|home| home.is_absolute() && home.is_dir())
        .unwrap_or_else(|| "/".into())
}

/// Where to run a command that should meet the programs `repo` pins, as a
/// version manager's per-directory `claude`: `repo`, else a [`lasting`] dir
/// while it's missing.
pub fn repo_or_lasting(repo: &Path, var: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    match runs_commands(repo) {
        true => repo.to_path_buf(),
        false => lasting(var),
    }
}

/// Whether a command can run in `repo`: it's there, and named from the root.
pub fn runs_commands(repo: &Path) -> bool {
    repo.is_absolute() && repo.is_dir()
}

/// A dir that can't be found because the variable it comes from is unset.
/// Its message names that variable, or every one that sets the config dir.
/// A caller that prints [`Unset::fix`] itself pairs it with [`Unset::problem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unset {
    Home,
    State,
    Config,
}

impl Unset {
    fn var(self) -> &'static str {
        match self {
            Unset::Home => HOME,
            Unset::State if cfg!(windows) => "LOCALAPPDATA",
            Unset::Config if cfg!(windows) => "APPDATA",
            Unset::State | Unset::Config => HOME,
        }
    }

    /// What's wrong, without the [`fix`](Unset::fix).
    pub fn problem(self) -> String {
        match self {
            Unset::Config => "no config dir".into(),
            Unset::Home | Unset::State => format!("{} is not set", self.var()),
        }
    }

    /// The variables any one of which, set, finds the dir.
    pub fn fix(self) -> String {
        match self {
            Unset::State if cfg!(windows) => format!("set {} or XDG_STATE_HOME", self.var()),
            Unset::Config => {
                format!("set {}, XDG_CONFIG_HOME or LOOPHERD_CONFIG_DIR", self.var())
            }
            Unset::Home | Unset::State => format!("set {}", self.var()),
        }
    }
}

impl std::fmt::Display for Unset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unset::Config => write!(f, "{} ({})", self.problem(), self.fix()),
            Unset::Home | Unset::State => f.write_str(&self.problem()),
        }
    }
}

impl std::error::Error for Unset {}

fn set(var: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<OsString> {
    var(name).filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.into())
        }
    }

    #[test]
    fn loopherd_config_dir_wins_over_xdg_config_home() {
        let var = env(&[("LOOPHERD_CONFIG_DIR", "/c"), ("XDG_CONFIG_HOME", "/x")]);

        assert_eq!(config(var), Some(PathBuf::from("/c")));
    }

    #[test]
    fn a_lasting_dir_is_the_home_or_the_root_when_the_home_is_unusable() {
        let real = tempfile::tempdir().unwrap();
        let home = real.path().to_path_buf();

        assert_eq!(lasting(|_| Some(home.clone().into())), home);
        for unusable in [None, Some("."), Some("/no/such/home")] {
            let dir = lasting(|_| unusable.map(Into::into));

            assert_eq!(dir, PathBuf::from("/"), "{unusable:?}");
        }
    }

    #[test]
    fn a_repo_is_used_while_it_exists_and_a_lasting_dir_when_it_cant_be() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let var = |_: &str| Some(home.path().into());

        assert_eq!(repo_or_lasting(repo.path(), var), repo.path());
        for unusable in ["/no/such/repo", "."] {
            let dir = repo_or_lasting(Path::new(unusable), var);

            assert_eq!(dir, home.path(), "{unusable}");
        }
    }

    #[test]
    fn xdg_dirs_override_the_os_defaults() {
        let var = env(&[
            ("XDG_CONFIG_HOME", "/x"),
            ("XDG_STATE_HOME", "/s"),
            ("APPDATA", "/roaming"),
            ("LOCALAPPDATA", "/local"),
        ]);

        assert_eq!(config(&var), Some(PathBuf::from("/x/loopherd")));
        assert_eq!(state(&var), Some(PathBuf::from("/s/loopherd")));
    }

    #[test]
    fn claude_config_dir_wins_over_the_home() {
        let var = env(&[("CLAUDE_CONFIG_DIR", "/elsewhere"), (HOME, "/h")]);

        assert_eq!(claude(var), Some(PathBuf::from("/elsewhere")));
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        let var = env(&[("LOOPHERD_CONFIG_DIR", ""), ("XDG_CONFIG_HOME", "/x")]);

        assert_eq!(config(var), Some(PathBuf::from("/x/loopherd")));
    }

    #[cfg(unix)]
    #[test]
    fn without_overrides_unix_dirs_sit_in_home() {
        let var = env(&[("HOME", "/h"), ("USERPROFILE", "/p"), ("APPDATA", "/a")]);

        assert_eq!(config(&var), Some(PathBuf::from("/h/.config/loopherd")));
        assert_eq!(state(&var), Some(PathBuf::from("/h/.local/state/loopherd")));
        assert_eq!(claude(&var), Some(PathBuf::from("/h/.claude")));
    }

    #[cfg(windows)]
    #[test]
    fn without_overrides_windows_dirs_sit_in_appdata_localappdata_and_the_profile() {
        let var = env(&[
            ("HOME", r"C:\msys\home"),
            ("USERPROFILE", r"C:\Users\me"),
            ("APPDATA", r"C:\Users\me\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
        ]);

        assert_eq!(
            config(&var),
            Some(PathBuf::from(r"C:\Users\me\AppData\Roaming\loopherd"))
        );
        assert_eq!(
            state(&var),
            Some(PathBuf::from(r"C:\Users\me\AppData\Local\loopherd"))
        );
        assert_eq!(claude(&var), Some(PathBuf::from(r"C:\Users\me\.claude")));
    }

    #[cfg(unix)]
    #[test]
    fn on_unix_every_unset_dir_names_home_and_config_its_overrides() {
        for unset in [Unset::Home, Unset::State] {
            assert_eq!(unset.to_string(), "HOME is not set");
        }
        assert_eq!(
            Unset::Config.to_string(),
            "no config dir (set HOME, XDG_CONFIG_HOME or LOOPHERD_CONFIG_DIR)"
        );
        assert_eq!(Unset::Home.fix(), "set HOME");
        assert_eq!(Unset::State.fix(), "set HOME");
        assert_eq!(
            Unset::Config.fix(),
            "set HOME, XDG_CONFIG_HOME or LOOPHERD_CONFIG_DIR"
        );
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_an_unset_dir_names_its_own_variable() {
        assert_eq!(Unset::Home.to_string(), "USERPROFILE is not set");
        assert_eq!(Unset::Home.fix(), "set USERPROFILE");
        assert_eq!(Unset::State.to_string(), "LOCALAPPDATA is not set");
        assert_eq!(Unset::State.fix(), "set LOCALAPPDATA or XDG_STATE_HOME");
        assert_eq!(
            Unset::Config.to_string(),
            "no config dir (set APPDATA, XDG_CONFIG_HOME or LOOPHERD_CONFIG_DIR)"
        );
        assert_eq!(
            Unset::Config.fix(),
            "set APPDATA, XDG_CONFIG_HOME or LOOPHERD_CONFIG_DIR"
        );
    }

    #[cfg(windows)]
    #[test]
    fn without_appdata_windows_has_no_config_or_state_dir() {
        let var = env(&[("USERPROFILE", r"C:\Users\me")]);

        assert_eq!(config(&var), None);
        assert_eq!(state(&var), None);
    }
}
