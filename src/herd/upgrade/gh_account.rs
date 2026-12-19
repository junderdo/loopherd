//! The `gh-account` prompt edit: `{gh_account}` wherever a prompt names the
//! herd's recorded login as the one it runs gh as, as init writes it now (D350).

use super::prompt::{Placed, PromptEdit};
use crate::herd::gh_account::{literal_logins, with_placeholder};

/// The herd's recorded account, the one login it rewrites.
#[derive(Clone)]
pub struct GhAccount {
    pub account: String,
}

impl PromptEdit for GhAccount {
    /// One replacement, from the first place the login is named to the last,
    /// so an inline prompt's quoting is matched once. A prompt running gh as
    /// another login is `Unplaced { matches: 0 }`: the herd's login isn't named.
    fn replacements(&self, prompt: &str) -> Placed<Vec<(String, String)>> {
        let logins = literal_logins(prompt);
        let login = match logins.len() {
            0 => return Placed::Has,
            1 => logins.first().expect("one login"),
            n => return Placed::Unplaced { matches: n },
        };
        if !login.eq_ignore_ascii_case(&self.account) {
            return Placed::Unplaced { matches: 0 };
        }
        let now = with_placeholder(prompt, login);
        let start = common_prefix(prompt, &now);
        let end = common_suffix(&prompt[start..], &now[start..]);
        Placed::Edited(vec![(
            prompt[start..prompt.len() - end].to_string(),
            now[start..now.len() - end].to_string(),
        )])
    }

    fn unplaced(&self, logins: usize) -> String {
        match logins {
            0 => format!("a gh account other than {} is named", self.account),
            n => format!("{n} gh accounts are named"),
        }
    }

    fn place_name(&self) -> String {
        "where it names its gh account".into()
    }

    fn snippet(&self, _prompt: &str) -> String {
        "{gh_account}".into()
    }
}

/// The bytes `a` and `b` start with alike, ending on a character boundary.
fn common_prefix(a: &str, b: &str) -> usize {
    let mut n = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    while !a.is_char_boundary(n) {
        n -= 1;
    }
    n
}

/// The bytes `a` and `b` end with alike, starting on a character boundary.
fn common_suffix(a: &str, b: &str) -> usize {
    let mut n = (a.bytes().rev())
        .zip(b.bytes().rev())
        .take_while(|(x, y)| x == y)
        .count();
    while !a.is_char_boundary(a.len() - n) {
        n -= 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acme() -> GhAccount {
        GhAccount {
            account: "acme".into(),
        }
    }

    #[test]
    fn a_prompt_naming_one_login_has_it_replaced_from_its_first_mention_to_its_last() {
        let prompt = "Hi.\nPush as acme:\n`gh auth token --user acme)` as acme/w.\nBye.\n";
        assert_eq!(
            acme().place(prompt),
            Placed::Edited(
                "Hi.\nPush as {gh_account}:\n`gh auth token --user {gh_account})` as acme/w.\nBye.\n"
                    .into()
            )
        );
    }

    #[test]
    fn a_prompt_naming_no_login_has_it_and_one_naming_two_is_not_placed() {
        assert_eq!(
            acme().place("`gh auth token --user {gh_account})`"),
            Placed::Has
        );
        assert_eq!(acme().place("no gh here"), Placed::Has);
        assert_eq!(
            acme().place("gh auth token --user acme) gh auth token --user bob)"),
            Placed::Unplaced { matches: 2 }
        );
    }

    #[test]
    fn a_prompt_running_gh_as_another_login_is_not_placed_and_one_in_another_case_is() {
        let bot = "Push as bot with `GH_TOKEN=$(gh auth token --user bot) git push`.\n";
        assert_eq!(acme().place(bot), Placed::Unplaced { matches: 0 });
        assert_eq!(
            acme().place("Push as Acme with `gh auth token --user Acme`.\n"),
            Placed::Edited(
                "Push as {gh_account} with `gh auth token --user {gh_account}`.\n".into()
            )
        );
    }

    #[test]
    fn an_inline_prompt_keeps_its_quoting() {
        let value: toml_edit::Value =
            r#""Claim: `jq '. == \"acme\"'`, then `gh auth token --user acme`.""#
                .parse()
                .unwrap();
        let Some(Placed::Edited(new)) = acme().place_in_toml(&value) else {
            panic!("not placed");
        };
        assert_eq!(
            new.to_string(),
            r#""Claim: `jq '. == (\"{gh_account}\" | ascii_downcase)'`, then `gh auth token --user {gh_account}`.""#
        );
    }
}
