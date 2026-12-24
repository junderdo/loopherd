//! The gh account a prompt acts as: `{gh_account}`, which the host that runs
//! the prompt fills, or a login written literally, which would act as that
//! login on every host (D350).

mod logins;

use std::collections::BTreeSet;

use anyhow::{Context, Result};

use super::{Paths, load, read_prompt};
use crate::config::ConfigFile;
use crate::template::Template;
use logins::Logins;

/// What `add` fills with the account the herd's prompts run gh as (D308).
pub const PLACEHOLDER: &str = "{gh_account}";

const TOKEN: &str = "gh auth token --user ";

/// Where a login follows as the account a command or sentence acts as:
/// `--user`, `--assignee` and `--add-assignee`, and prose's "as <login>".
const BEFORE_LOGIN: [&str; 3] = ["--user ", "assignee ", " as "];

/// The claim check's comparison, which init writes against the lowercased login.
const CLAIM_CHECK: &str = r#"("{gh_account}" | ascii_downcase)"#;

/// The jq for every comment's body, which the claim check read claims from
/// while prompts named the account itself.
pub const EVERY_COMMENT: &str = ".comments[].body";

/// The jq for the bodies of the herd's own account's comments, which the claim
/// check reads claims from (D313).
pub const OWN_COMMENTS: &str = r#".comments[] | select(.author.login | ascii_downcase == ("{gh_account}" | ascii_downcase)) | .body"#;

/// The logins `prompt` runs gh as literally, one per `gh auth token --user <login>`.
pub fn literal_logins(prompt: &str) -> BTreeSet<&str> {
    prompt
        .split(TOKEN)
        .skip(1)
        .filter_map(|after| {
            after
                .split(|c: char| c == ')' || c == '`' || c.is_whitespace())
                .next()
        })
        .filter(|login| !login.is_empty() && *login != PLACEHOLDER)
        .collect()
}

/// `prompt` with each place it names `login` as the account it acts as
/// written as `{gh_account}`; any other mention, such as `login/repo`, is kept.
/// A claim check that names `login` then counts only that account's claims.
pub fn with_placeholder(prompt: &str, login: &str) -> String {
    let claim = format!(". == \"{}\"", login.to_ascii_lowercase());
    let mut out = match prompt.contains(&claim) {
        true => prompt
            .replace(&claim, &format!(". == {CLAIM_CHECK}"))
            .replace(EVERY_COMMENT, OWN_COMMENTS),
        false => prompt.to_string(),
    };
    for before in BEFORE_LOGIN {
        out = replaced_after(&out, &format!("{before}{login}"), before);
    }
    out
}

/// The account `herd`'s prompts act as on this machine: a joined host's
/// `[gh_accounts]` entry, else the herd's recorded account.
pub fn on_this_host(paths: &Paths, local: &ConfigFile, herd: &str) -> Option<String> {
    let entry = local.gh_accounts.get(herd).filter(|_| local.joined());
    entry
        .cloned()
        .or_else(|| crate::init::recorded_account(paths, herd))
}

/// The first login `prompt` runs gh as or assigns literally that isn't
/// `account`; `@me` and placeholders such as `{requested_by}` aren't logins.
/// gh finds a token by the exact login, while GitHub assigns in any case.
pub fn other_login<'a>(prompt: &'a str, account: &str) -> Option<&'a str> {
    let Logins { runs_as, assigns } = Logins::in_prompt(prompt);
    let runs_as = runs_as.into_iter().filter(|login| *login != account);
    let assigns = (assigns.into_iter()).filter(|login| !login.eq_ignore_ascii_case(account));
    runs_as.chain(assigns).next()
}

/// Whether `check` runs gh as or assigns `account`, in any case and any form gh takes.
pub fn check_names(check: &str, account: &str) -> bool {
    let Logins { runs_as, assigns } = Logins::in_prompt(check);
    (runs_as.iter().chain(&assigns)).any(|login| login.eq_ignore_ascii_case(account))
}

/// The token `host`'s gh holds for `account`, which `herd`'s members act as.
pub fn token(paths: &Paths, account: &str, host: &str, herd: &str) -> Result<String> {
    (paths.gh_token)(account)
        .with_context(|| unasked(account, host))?
        .with_context(|| not_logged_in(account, host, herd))
}

/// Why it isn't known whether `host`'s gh holds a token for `account`.
pub fn unasked(account: &str, host: &str) -> String {
    format!("couldn't ask gh on {host} for {account}'s token")
}

/// Why a member of `herd` can't act as `account` on `host`, whose gh holds no token for it.
pub fn not_logged_in(account: &str, host: &str, herd: &str) -> String {
    format!(
        "{account} isn't logged in to gh on {host}; run gh auth login, \
         or set [gh_accounts] {herd} in config.toml"
    )
}

/// How to give a herd that records no gh account one.
pub const RECORD_ONE: &str = "record it as `gh_account = \"<login>\"` in the herd file";

/// A fault in `herd`'s gh account that `add` would meet only on starting a member.
pub struct Fault {
    /// What doctor names its check after, following `herd <name> `.
    pub check: &'static str,
    pub what: String,
    pub fix: String,
}

/// `herd`'s faults: prompts and checks writing `{gh_account}` with no account
/// here to fill it, a `gh_account` that isn't a login, and checks that run gh as a
/// login other than `gh_account` or, without one, than each other.
pub fn faults(paths: &Paths, local: &ConfigFile, herd: &str) -> Vec<Fault> {
    let writing = templates_writing(paths, herd);
    let unfilled = !writing.is_empty() && on_this_host(paths, local, herd).is_none();
    let unfilled = unfilled.then(|| Fault {
        check: "gh_account",
        what: format!(
            "{} {PLACEHOLDER}, but herd {herd} records no gh account",
            each_writes(&writing)
        ),
        fix: RECORD_ONE.to_string(),
    });
    let key = crate::init::account_key(paths, herd);
    let checks: Vec<Fault> = match &key {
        Some(key) if crate::init::is_github_name(key) => checks_naming_another(paths, herd, key),
        Some(key) => [invalid_key(paths, herd, key)]
            .into_iter()
            .chain(mixed_checks(paths, herd))
            .collect(),
        None => mixed_checks(paths, herd).into_iter().collect(),
    };
    unfilled.into_iter().chain(checks).collect()
}

/// The fault of `herd`'s `gh_account` when `key` can't be a GitHub login.
fn invalid_key(paths: &Paths, herd: &str, key: &str) -> Fault {
    let recorded = match crate::init::recorded_account(paths, herd) {
        Some(login) => format!("{login}, from its checks"),
        None => "no gh account".into(),
    };
    Fault {
        check: "gh_account key",
        what: format!(
            "gh_account = {key:?} isn't a GitHub login, so herd {herd} records {recorded}"
        ),
        fix: "set gh_account to a GitHub login in the herd file".into(),
    }
}

/// The fault of `herd`'s checks that run gh as a literal login other than `account`, its key.
fn checks_naming_another(paths: &Paths, herd: &str, account: &str) -> Vec<Fault> {
    let mut others = crate::init::check_logins(paths, herd);
    others.retain(|(_, login)| login != account);
    if others.is_empty() {
        return vec![];
    }
    vec![Fault {
        check: "gh logins",
        what: format!(
            "herd {herd} records gh_account {account}, but templates' checks run gh as another \
             login: {}",
            each_login(&others)
        ),
        fix: format!("write {PLACEHOLDER} in those templates' done and merged, or fix gh_account"),
    }]
}

/// The fault of `herd`'s checks that run gh as logins that differ from each
/// other in more than case, which GitHub ignores.
fn mixed_checks(paths: &Paths, herd: &str) -> Option<Fault> {
    let logins = crate::init::check_logins(paths, herd);
    let differ = logins
        .iter()
        .any(|(_, login)| !login.eq_ignore_ascii_case(&logins[0].1));
    differ.then(|| Fault {
        check: "gh logins",
        what: format!(
            "templates' checks run gh as different logins: {}, so herd {herd} records {}",
            each_login(&logins),
            crate::init::recorded_account(paths, herd)
                .as_deref()
                .unwrap_or("none")
        ),
        fix: "run every template's done and merged as one login".into(),
    })
}

fn each_login(logins: &[(String, String)]) -> String {
    let each: Vec<String> = (logins.iter())
        .map(|(template, login)| format!("{template} as {login}"))
        .collect();
    each.join(", ")
}

/// A template and which of its `prompt`, `done` and `merged` write `{gh_account}`.
type Writing = (String, Vec<&'static str>);

/// `writing` as the subject and verb of a sentence: "template issue's done writes".
fn each_writes(writing: &[Writing]) -> String {
    let each: Vec<String> = (writing.iter())
        .map(|(template, fields)| {
            let fields = match fields.as_slice() {
                [rest @ .., last] if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
                fields => fields.concat(),
            };
            format!("{template}'s {fields}")
        })
        .collect();
    let templates = if each.len() == 1 {
        "template"
    } else {
        "templates"
    };
    let fields: usize = writing.iter().map(|(_, fields)| fields.len()).sum();
    let write = if fields == 1 { "writes" } else { "write" };
    format!("{templates} {} {write}", each.join(", "))
}

/// Whether any of `herd`'s template prompts writes `{gh_account}`.
pub fn used_by_a_prompt(paths: &Paths, herd: &str) -> bool {
    (templates_writing(paths, herd).iter()).any(|(_, fields)| fields.contains(&"prompt"))
}

/// Each of `herd`'s templates that writes `{gh_account}`, by name.
fn templates_writing(paths: &Paths, herd: &str) -> Vec<Writing> {
    let Ok(file) = load(paths, herd) else {
        return vec![];
    };
    let writes = |text: &str| Template::parse(text).is_ok_and(|text| text.uses(super::GH_ACCOUNT));
    let writing = file.template.iter().map(|(name, template)| {
        let prompt = read_prompt(&template.prompt, &template.prompt_file, paths).ok();
        let fields = [
            ("prompt", prompt.as_ref().map(|prompt| prompt.text.as_str())),
            ("done", template.done.as_deref()),
            ("merged", template.merged.as_deref()),
        ];
        let fields = fields
            .into_iter()
            .filter(|(_, text)| text.is_some_and(writes))
            .map(|(field, _)| field);
        (name.clone(), fields.collect())
    });
    writing
        .filter(|(_, fields): &Writing| !fields.is_empty())
        .collect()
}

/// `herd`'s recorded account and each template whose prompt names it
/// literally; none when the herd records no account.
pub fn templates_naming_account(paths: &Paths, herd: &str) -> Option<(String, Vec<String>)> {
    let account = crate::init::recorded_account(paths, herd)?;
    let file = load(paths, herd).ok()?;
    let naming = file.template.iter().filter(|(_, template)| {
        read_prompt(&template.prompt, &template.prompt_file, paths)
            .is_ok_and(|prompt| with_placeholder(&prompt.text, &account) != prompt.text)
    });
    let naming = naming.map(|(name, _)| name.clone()).collect();
    Some((account, naming))
}

/// `text` with each `from` that ends at a word's end written as `before{gh_account}`.
fn replaced_after(text: &str, from: &str, before: &str) -> String {
    let ends_word = |rest: &str| {
        rest.chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '-' && c != '/')
    };
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let after = &rest[at + from.len()..];
        out.push_str(&rest[..at]);
        match ends_word(after) {
            true => out.push_str(&format!("{before}{PLACEHOLDER}")),
            false => out.push_str(from),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompts_literal_logins_are_those_it_takes_a_token_for() {
        let prompt = "`GH_TOKEN=$(gh auth token --user acme)` and \
                      `GH_TOKEN=${GH_TOKEN:-$(gh auth token --user Bob)}`, \
                      `gh auth token --user {gh_account}`, `gh auth token --user carol`";
        assert_eq!(
            literal_logins(prompt).into_iter().collect::<Vec<_>>(),
            ["Bob", "acme", "carol"]
        );
    }

    #[test]
    fn every_place_init_names_the_account_becomes_the_placeholder() {
        let prompt = "Run every gh command as acme, prefixed with\n\
             `GH_TOKEN=$(gh auth token --user acme)` as in the commands below.\n\
             Push the branch as acme: `gh pr create --repo acme/widgets --assignee acme --title`,\n\
             then `gh issue edit 7 --repo acme/widgets --add-assignee acme`.\n\
             It pushes as acme with `git push`.\n\
             all(.assignees[].login | ascii_downcase; . == \"acme\")";
        assert_eq!(
            with_placeholder(prompt, "acme"),
            "Run every gh command as {gh_account}, prefixed with\n\
             `GH_TOKEN=$(gh auth token --user {gh_account})` as in the commands below.\n\
             Push the branch as {gh_account}: `gh pr create --repo acme/widgets --assignee {gh_account} --title`,\n\
             then `gh issue edit 7 --repo acme/widgets --add-assignee {gh_account}`.\n\
             It pushes as {gh_account} with `git push`.\n\
             all(.assignees[].login | ascii_downcase; . == (\"{gh_account}\" | ascii_downcase))"
        );
    }

    #[test]
    fn a_claim_check_naming_the_account_comes_to_count_only_its_claims() {
        let placed = with_placeholder("[.comments[].body] | . == \"acme\"", "acme");
        assert_eq!(
            placed,
            format!("[{OWN_COMMENTS}] | . == (\"{{gh_account}}\" | ascii_downcase)")
        );
        assert_eq!(with_placeholder(&placed, "acme"), placed);
        let other = "[.comments[].body] | . == \"bob\"";
        assert_eq!(with_placeholder(other, "acme"), other);
    }

    #[test]
    fn a_longer_login_or_a_repo_path_is_not_the_account() {
        let prompt = "as acme-bot, --user acmes, as acme/widgets, . == \"acmes\"";
        assert_eq!(with_placeholder(prompt, "acme"), prompt);
    }

    #[test]
    fn a_mixed_case_login_matches_the_claim_checks_lowercased_one() {
        assert_eq!(
            with_placeholder("--user Acme) . == \"acme\"", "Acme"),
            "--user {gh_account}) . == (\"{gh_account}\" | ascii_downcase)"
        );
    }

    #[test]
    fn a_word_of_prose_after_a_flag_is_no_login() {
        for prompt in [
            "Never pass --assignee as anything but @me.",
            "Run gh auth token --user with your own login.",
            "Pass `--assignee` only once, and --assignee to nobody else.",
            "Take `gh auth token` and then git push -u origin HEAD.",
            "Take gh auth token and then git push -u origin HEAD.",
            "Approve with `gh pr review -a 7`, list with `ls -a src`.",
            "`gh auth token\ngit push -u origin HEAD`",
            "gh pr create --assignee @me, --assignee={requested_by} -a \"$LOGIN\"",
        ] {
            assert_eq!(other_login(prompt, "acme"), None, "{prompt}");
        }
    }

    #[test]
    fn a_login_spelled_like_a_word_of_prose_is_one_in_a_command() {
        for prompt in ["`gh pr create --assignee only`", "--assignee=only"] {
            assert_eq!(other_login(prompt, "acme"), Some("only"), "{prompt}");
        }
    }

    #[test]
    fn every_way_gh_takes_an_assignee_names_a_login() {
        for prompt in [
            "Open the PR with --assignee carol, then stop.",
            "--assignee=carol",
            "--assignee=\"carol\"",
            "--assignee 'carol'",
            "--assignee acme,carol",
            "--assignee=@me,carol",
            "--assignee  carol",
            "--assignee\tcarol",
            "gh pr create \\\n  --assignee \\\n  carol",
            "gh pr create -a carol",
            "gh pr create -a=carol",
            "gh pr create -acarol",
            "gh issue create -a acme,carol",
            "```sh\ngh pr create --fill -a carol\n```",
            "`gh pr create --title \"fix(LH-1): a; b\" -a carol`",
            "run \"gh pr create --assignee carol\"",
        ] {
            assert_eq!(other_login(prompt, "acme"), Some("carol"), "{prompt}");
        }
    }

    #[test]
    fn every_way_gh_takes_a_tokens_user_names_a_login() {
        for prompt in [
            "gh auth token --user carol",
            "gh auth token --user=carol",
            "gh auth token  --user\tcarol",
            "gh auth token -u carol",
            "gh auth token -u=carol",
            "gh auth token -ucarol",
            "gh auth token --hostname github.com --user carol",
            "gh auth token -h github.com -u carol",
            "gh auth token --secure-storage --user carol",
            "GH_TOKEN=\"$(gh auth token -u carol)\" git push -u origin HEAD",
            "GH_TOKEN=\"$(gh auth token --user \"carol\")\" git push",
            "GH_TOKEN=\"$(gh auth token -u \"carol\")\" git push",
            "GH_TOKEN=\"$(gh auth token --user=\"carol\")\" git push",
            "GH_TOKEN=\"$(gh auth token --user 'carol')\" git push",
            "GH_TOKEN=\"${GH_TOKEN:-$(gh auth token -u \"carol\")}\" git push",
            "test -n \"$(GH_TOKEN=\"$(gh auth token -u \"carol\")\" gh pr list)\"",
            "GH_TOKEN=\"$(gh auth token \\\n  --user \"carol\")\" git push",
            "sh -c \"gh auth token --user \\\"carol\\\"\"",
            "GH_TOKEN=${GH_TOKEN:-$(gh auth token --user carol)} gh pr list",
        ] {
            assert_eq!(other_login(prompt, "acme"), Some("carol"), "{prompt}");
        }
    }

    #[test]
    fn a_gh_called_by_its_path_or_in_quotes_names_a_login() {
        for gh in [
            "/usr/local/bin/gh",
            "~/bin/gh",
            "\"/opt/homebrew/bin/gh\"",
            r"C:\tools\gh.exe",
            "gh.exe",
            "sh -c \"gh",
        ] {
            for args in ["auth token --user carol", "pr create -a carol"] {
                let prompt = format!("GH_TOKEN=$({gh} {args}) git push");
                assert_eq!(other_login(&prompt, "acme"), Some("carol"), "{prompt}");
            }
        }
        let another_program = "/usr/bin/high auth token --user carol";
        assert_eq!(other_login(another_program, "acme"), None);
    }
}
