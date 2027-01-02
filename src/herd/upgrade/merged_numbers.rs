//! A `merged` check that counts the PRs `gh pr list` finds, made to print
//! their numbers (D471).

use toml_edit::Value;

use crate::init::{NAMED_MERGES, UNNAMED_MERGES};

/// How a check that prints no number ends: as init wrote it, and by hand.
const COUNTING: [&str; 2] = [UNNAMED_MERGES, "--jq length | grep -qx 1"];

/// `old` printing PR numbers, in its own quoting where that can hold it and
/// with its comments; none for a check that isn't `gh pr list` counting PRs.
pub fn naming_merges(old: &Value) -> Option<Value> {
    let check = old.as_str()?;
    let (list, form) = COUNTING
        .into_iter()
        .find_map(|form| Some((check.trim_end().strip_suffix(form)?, form)))?;
    if !lists_pr_numbers(&open_command(list)?) {
        return None;
    }
    let after = &check[list.len() + form.len()..];
    let new = format!("{list}{NAMED_MERGES}{after}");
    let mut value = requoted(old, form, &new).unwrap_or_else(|| Value::from(new.as_str()));
    *value.decor_mut() = old.decor().clone();
    Some(value)
}

/// `old` with its last `form` replaced in its raw text, when that reads as `new`.
fn requoted(old: &Value, form: &str, new: &str) -> Option<Value> {
    let Value::String(formatted) = old else {
        return None;
    };
    let raw = formatted.as_repr()?.as_raw().as_str()?;
    let (before, after) = raw.rsplit_once(form)?;
    let value: Value = format!("{before}{NAMED_MERGES}{after}").parse().ok()?;
    (value.as_str() == Some(new)).then_some(value)
}

/// Whether `words` run `gh pr list` with `number` among its `--json` fields.
fn lists_pr_numbers(words: &[String]) -> bool {
    // `gh pr` takes its repo before `list` too.
    let mut rest = vec![];
    let mut all = words.iter().map(String::as_str);
    while let Some(word) = all.next() {
        match word {
            "-R" | "--repo" => drop(all.next()),
            word if word.starts_with("--repo=") => {}
            word => rest.push(word),
        }
    }
    let Some(at) = (rest.windows(3)).position(|w| matches!(w, ["gh", "pr", "list" | "ls"])) else {
        return false;
    };
    let flags = &rest[at + 3..];
    let following = flags.iter().skip(1).map(Some).chain([None]);
    flags.iter().zip(following).any(|(flag, next)| {
        let fields = match *flag {
            "--json" => next.copied(),
            flag => flag.strip_prefix("--json="),
        };
        fields.is_some_and(|fields| fields.split(',').any(|field| field == "number"))
    })
}

/// The words, unquoted, of the shell command still open at the end of `text`,
/// which the next word would join; none where a quote or a word is cut short.
fn open_command(text: &str) -> Option<Vec<String>> {
    #[derive(Default)]
    struct Open {
        words: Vec<String>,
        word: Option<String>,
    }
    impl Open {
        fn push(&mut self, c: char) {
            self.word.get_or_insert_default().push(c);
        }
        fn end_word(&mut self) {
            self.words.extend(self.word.take());
        }
    }
    let mut command = Open::default();
    // The commands around a `(` or `$(` not yet closed.
    let mut outer = vec![];
    let mut previous = ' ';
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                '\n' => {}
                escaped => command.push(escaped),
            },
            '\'' | '"' => {
                command.word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        end if end == c => break,
                        '\\' if c == '"' => match chars.next()? {
                            '\n' => {}
                            escaped => command.push(escaped),
                        },
                        quoted => command.push(quoted),
                    }
                }
            }
            '#' if command.word.is_none() => while chars.next_if(|c| *c != '\n').is_some() {},
            '(' => outer.push(std::mem::take(&mut command)),
            ')' => command = outer.pop()?,
            // As in `2>&1` and `&>file`, a redirection.
            '&' if matches!(previous, '>' | '<') || chars.peek() == Some(&'>') => command.push(c),
            ';' | '&' | '|' | '\n' | '`' => command = Open::default(),
            c if c.is_whitespace() => command.end_word(),
            c => command.push(c),
        }
        previous = c;
    }
    command.word.is_none().then_some(command.words)
}
