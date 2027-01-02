//! `loopherd lead-defaults --set`: it refuses new defaults that would make a
//! valid herd invalid, and repairs a wrong-typed switch.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

mod no_herdr;

const CONFIG: &str = "# the human's own notes\n[lead_defaults]\nmerge = true\n";

/// Its lead leaves merge to the default and guards merges by credentials with
/// every Unix socket open, which is valid only while merge is on by default.
const OPEN_SOCKETS: &str = "[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
     unix_sockets = \"all\"\n[worker]\nsandbox = \"require\"\n";

struct Herds {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Herds {
    fn new(herds: &[(&str, &str)]) -> Herds {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("config/herds")).unwrap();
        fs::write(root.join("config/config.toml"), CONFIG).unwrap();
        for (name, body) in herds {
            let repo = format!("repo = {:?}\n", root.display().to_string());
            fs::write(root.join(format!("config/herds/{name}.toml")), repo + body).unwrap();
        }
        Herds { _dir: dir, root }
    }

    fn set(&self, list: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_loopherd"))
            .args(["lead-defaults", "--set", list])
            .env("LOOPHERD_CONFIG_DIR", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env_remove("LOOPHERD_BROKER_OF")
            .output()
            .unwrap()
    }

    fn write_config(&self, text: &str) {
        fs::write(self.root.join("config/config.toml"), text).unwrap();
    }

    fn config(&self) -> String {
        fs::read_to_string(self.root.join("config/config.toml")).unwrap()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn turning_merge_off_is_refused_while_it_would_invalidate_a_credentials_herd() {
    let herds = Herds::new(&[("open", OPEN_SOCKETS)]);

    let out = herds.set("none");

    assert!(!out.status.success(), "{out:?}");
    let err = stderr(&out);
    assert!(err.contains("herd open"), "{err}");
    assert!(
        err.contains("loopherd herd set open lead.merge true"),
        "{err}"
    );
    assert_eq!(herds.config(), CONFIG);
}

#[test]
fn keeping_merge_on_is_accepted_for_a_credentials_herd() {
    let herds = Herds::new(&[("open", OPEN_SOCKETS)]);

    let out = herds.set("merge");

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        herds.config().contains("install = false"),
        "{}",
        herds.config()
    );
}

#[test]
fn a_herd_already_invalid_neither_refuses_nor_is_named() {
    let empty_prompt = OPEN_SOCKETS.replace("prompt = \"go\"", "prompt = \" \"");
    let herds = Herds::new(&[("broken", &empty_prompt)]);

    let out = herds.set("none");

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!stderr(&out).contains("broken"), "{}", stderr(&out));
    assert!(
        herds.config().contains("merge = false"),
        "{}",
        herds.config()
    );
}

#[test]
fn a_wrong_typed_switch_is_repaired() {
    let herds = Herds::new(&[("open", OPEN_SOCKETS)]);
    herds.write_config("[lead_defaults]\nmerge = \"yes\"\n");

    let out = herds.set("merge");

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        herds.config().contains("merge = true"),
        "{}",
        herds.config()
    );
}
