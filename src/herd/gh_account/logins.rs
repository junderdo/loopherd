//! The logins a prompt gives gh: the one whose token it takes, and the ones
//! it assigns.

const QUOTES: [char; 2] = ['"', '\''];

/// What ends a command's words, unless quoted.
const ENDS: [char; 6] = ['\n', '(', ')', ';', '|', '&'];

const CONTINUED_LINE: &str = "\\\n";

/// Words that follow a flag in a sentence about it, as in "never pass
/// `--assignee` as …"; written in a command, each is still a login.
const PROSE: [&str; 48] = [
    "a", "again", "always", "an", "and", "any", "anyone", "are", "as", "at", "but", "by", "can",
    "except", "flag", "flags", "for", "from", "if", "in", "instead", "is", "it", "must", "never",
    "nobody", "not", "of", "on", "once", "only", "or", "should", "so", "takes", "that", "the",
    "then", "this", "to", "unless", "when", "where", "which", "with", "without", "you", "your",
];

struct Flag {
    long: &'static str,
    short: &'static str,
}

const USER: Flag = Flag {
    long: "--user",
    short: "-u",
};

const ASSIGNEE: Flag = Flag {
    long: "--assignee",
    short: "-a",
};

#[derive(Default)]
pub struct Logins<'a> {
    /// Each login a `gh auth token` takes the token of.
    pub runs_as: Vec<&'a str>,
    /// Each login an `--assignee`, or `-a` of a `gh pr create` or `gh issue create`, names.
    pub assigns: Vec<&'a str>,
}

impl<'a> Logins<'a> {
    pub fn in_prompt(prompt: &'a str) -> Logins<'a> {
        let mut logins = Logins::default();
        // Inline code and fenced blocks alike sit at the odd places.
        for (place, text) in prompt.split('`').enumerate() {
            logins.read(text, place % 2 == 1);
        }
        logins
    }

    fn read(&mut self, text: &'a str, in_code: bool) {
        for words in commands(text) {
            for quoted in words.iter().filter_map(|word| quoted_in(word)) {
                self.read(quoted, in_code);
            }
            self.read_command(&words, in_code);
        }
    }

    fn read_command(&mut self, words: &[&'a str], in_code: bool) {
        for at in 0..words.len() {
            if let Some(value) = ASSIGNEE.long_value(&words[at..]) {
                self.assigns.extend(value.logins(in_code));
            }
            if !is_gh(words[at]) {
                continue;
            }
            match &words[at + 1..] {
                ["auth", "token", args @ ..] => {
                    let values = flags(args).filter_map(|flag| USER.value(flag));
                    self.runs_as
                        .extend(values.flat_map(|value| value.logins(in_code)));
                }
                ["pr" | "issue", "create" | "new", args @ ..] => {
                    let values = flags(args).filter_map(|flag| ASSIGNEE.short_value(flag));
                    self.assigns
                        .extend(values.flat_map(|value| value.logins(in_code)));
                }
                _ => {}
            }
        }
    }
}

/// A flag's value: `Joined` to it as in `--user=carol`, which no sentence
/// writes, or the word `After` it.
enum Value<'a> {
    Joined(&'a str),
    After(&'a str),
}

impl<'a> Value<'a> {
    fn logins(self, in_code: bool) -> impl Iterator<Item = &'a str> {
        let (value, maybe_prose) = match self {
            Value::Joined(value) => (value, false),
            Value::After(value) => (value, !in_code),
        };
        value
            .split(',')
            .map(|login| login.trim_matches(['.', ':', '"', '\'', '\\']))
            .filter(move |login| is_login(login) && !(maybe_prose && PROSE.contains(login)))
    }
}

impl Flag {
    /// The value of this flag when `words` starts with it, spelled either way.
    fn value<'a>(&self, words: &[&'a str]) -> Option<Value<'a>> {
        self.long_value(words).or_else(|| self.short_value(words))
    }

    fn long_value<'a>(&self, words: &[&'a str]) -> Option<Value<'a>> {
        match rest_of(words, self.long)? {
            "" => words.get(1).copied().map(Value::After),
            joined => joined.strip_prefix('=').map(Value::Joined),
        }
    }

    fn short_value<'a>(&self, words: &[&'a str]) -> Option<Value<'a>> {
        match rest_of(words, self.short)? {
            "" => words.get(1).copied().map(Value::After),
            joined => Some(Value::Joined(joined.strip_prefix('=').unwrap_or(joined))),
        }
    }
}

/// What follows `flag` in the first of `words`.
fn rest_of<'a>(words: &[&'a str], flag: &str) -> Option<&'a str> {
    words.first()?.trim_start_matches(QUOTES).strip_prefix(flag)
}

/// `args` from each flag on, up to the first word that is neither a flag nor
/// right after one: gh's commands here take flags alone, so prose starts there.
fn flags<'w, 'a>(args: &'w [&'a str]) -> impl Iterator<Item = &'w [&'a str]> {
    let is_flag = |at: usize| args[at].starts_with('-');
    (0..args.len())
        .take_while(move |&at| is_flag(at) || (at > 0 && is_flag(at - 1)))
        .filter(move |&at| is_flag(at))
        .map(|at| &args[at..])
}

/// The words of each command in `text`, a quoted stretch being part of one word.
fn commands(text: &str) -> Vec<Vec<&str>> {
    let mut commands = vec![];
    let mut words = vec![];
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let taken = if rest.starts_with(CONTINUED_LINE) {
            CONTINUED_LINE.len()
        } else if ENDS.contains(&first) {
            commands.push(std::mem::take(&mut words));
            first.len_utf8()
        } else if first.is_whitespace() {
            first.len_utf8()
        } else {
            let length = word_length(rest);
            words.push(&rest[..length]);
            length
        };
        rest = &rest[taken..];
    }
    commands.push(words);
    commands
}

/// How much of `text` its first word takes. A quote opens at the word's start
/// or after `=`, so an apostrophe opens none, and closes on the same line
/// unless it holds a command substitution that spans lines.
fn word_length(text: &str) -> usize {
    let mut length = 0;
    let mut may_open = true;
    while let Some(c) = text[length..].chars().next() {
        let ends = c.is_whitespace() || ENDS.contains(&c);
        if ends || text[length..].starts_with(CONTINUED_LINE) {
            break;
        }
        length += c.len_utf8();
        if may_open && QUOTES.contains(&c) {
            length += closing(&text[length..], c).map_or(0, |close| close + c.len_utf8());
        }
        may_open = c == '=';
    }
    length
}

/// What `word` holds between its first quote and the one that closes it.
fn quoted_in(word: &str) -> Option<&str> {
    let (_, after) = word.split_once(QUOTES)?;
    let quote = word[..word.len() - after.len()].chars().next_back()?;
    Some(&after[..closing(after, quote)?])
}

/// Where the `quote` that `text` starts inside of closes, past any quotes in
/// a `$(…)` it holds. One whose nesting doesn't close ends at the next `quote` on its line.
fn closing(text: &str, quote: char) -> Option<usize> {
    let nested = (quote == '"').then(|| double_quoted(text)).flatten();
    nested.or_else(|| text.lines().next()?.find(quote))
}

/// The length of what a double quote opened, up to the one that closes it;
/// none when the line ends first, outside a `$(…)`.
fn double_quoted(text: &str) -> Option<usize> {
    let mut at = 0;
    loop {
        let rest = &text[at..];
        at += match rest.chars().next()? {
            '"' => return Some(at),
            '\n' => return None,
            '\\' => escaped(rest)?,
            '$' if rest.starts_with("$(") => 2 + substitution(&rest[2..])? + 1,
            c => c.len_utf8(),
        };
    }
}

/// The length of what a `$(` opened, up to the `)` that closes it.
fn substitution(text: &str) -> Option<usize> {
    let mut at = 0;
    loop {
        let rest = &text[at..];
        at += match rest.chars().next()? {
            ')' => return Some(at),
            '(' => 1 + substitution(&rest[1..])? + 1,
            '\'' => 1 + rest[1..].find('\'')? + 1,
            '"' => 1 + double_quoted(&rest[1..])? + 1,
            '\\' => escaped(rest)?,
            c => c.len_utf8(),
        };
    }
}

/// The length of the backslash `text` starts with and the character it escapes.
fn escaped(text: &str) -> Option<usize> {
    Some(1 + text[1..].chars().next()?.len_utf8())
}

/// `word` runs gh, by its name or its path.
fn is_gh(word: &str) -> bool {
    let program = word.trim_matches(QUOTES).rsplit(['/', '\\']).next();
    program.is_some_and(|name| name.strip_suffix(".exe").unwrap_or(name) == "gh")
}

/// `word` has the shape of a GitHub login, an enterprise's `name_company` included.
fn is_login(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with('-')
        && !word.ends_with('-')
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}
