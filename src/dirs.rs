//! Where loopherd and Claude Code keep their files on this OS, read from
//! environment variables through `var`, which counts an empty one as unset.

use std::ffi::OsString;
use std::path::PathBuf;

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

/// What the state dir needs and lacks, for its error.
pub fn state_unset() -> &'static str {
    if cfg!(windows) {
        "LOCALAPPDATA is not set"
    } else {
        "HOME is not set"
    }
}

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

    #[cfg(windows)]
    #[test]
    fn without_appdata_windows_has_no_config_or_state_dir() {
        let var = env(&[("USERPROFILE", r"C:\Users\me")]);

        assert_eq!(config(&var), None);
        assert_eq!(state(&var), None);
    }
}
