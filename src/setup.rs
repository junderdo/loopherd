//! `loopherd setup`: config.toml's machine-wide settings, the lead defaults,
//! the handoff limits and the startup revive, asked on a terminal or set by
//! flags (D39).

use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::config::{self, ConfigFile};
use crate::context::{self, DEFAULT_LIMIT, LARGEST_WINDOW, Limit, MIN_TOKENS};
use crate::herd::{self, Paths, SwitchValues};

/// One group of settings: `None` to ask it only while unset (all of them
/// under `again`), `Some(None)` to ask it, `Some(Some(value))` to set it.
pub struct Request<'a> {
    pub paths: &'a Paths,
    pub again: bool,
    /// Ask nothing about the lead defaults and name no flag for them, as the
    /// installers run setup: lead defaults are asked when `init` gives a herd a lead.
    pub skip_lead_defaults: bool,
    pub lead_defaults: Option<Option<String>>,
    pub context: Option<Option<String>>,
    pub revive_on_startup: Option<Option<String>>,
}

/// The terminal questions go to and answers come from.
pub struct Tty<'a> {
    pub input: &'a mut dyn BufRead,
    pub output: &'a mut dyn Write,
}

/// Each lead switch and what turning it on lets a lead do.
pub const SWITCH_HELP: [(&str, &str); 7] = [
    ("merge", "merge a PR its reviewer verified"),
    ("install", "run scripts/install and loopherd install-hook"),
    ("rebase", "have a member rebase and force-push"),
    (
        "new_tasks",
        "create tasks for minor or out-of-scope findings",
    ),
    (
        "design_escalation",
        "settle a design question a member raises",
    ),
    ("blocked_dialogs", "answer a member's blocking dialog"),
    (
        "follow_ups_ready",
        "file a qualifying review follow-up ready to claim",
    ),
];

const LEAD_FLAG: &str = "--lead-defaults <switches|none>";
const CONTEXT_FLAG: &str = "--context window=<n>,limit=<n>,shepherd=<n>";
const REVIVE_FLAG: &str = "--revive-on-startup <true|false>";
const REVIVE_KEY: &str = "herdr_plugin.revive_on_startup";

#[derive(Default)]
struct Limits {
    window: Option<u64>,
    limit: Option<Limit>,
    shepherd: Option<Limit>,
}

/// Sets what the flags give, then asks the groups `req` wants on `tty`, or
/// without one names the flags for those still unset. Refuses, changing
/// nothing, lead defaults that would make a valid herd invalid; ones answered
/// on `tty` it asks again until its input ends. Returns lines to print.
pub fn setup(req: Request, tty: Option<Tty>) -> Result<Vec<String>> {
    let config = &herd::config_file(req.paths);
    let file = config::read(config)?;
    let given =
        req.lead_defaults.is_some() || req.context.is_some() || req.revive_on_startup.is_some();
    let wants = |group: &Option<Option<String>>, unset: bool| match group {
        Some(value) => value.is_none(),
        None => !given && (req.again || unset),
    };
    let context_unset = file.context_window.is_none()
        && file.default_context_limit.is_none()
        && shepherd(&file).is_none();
    let switches_unset = !file
        .lead_defaults
        .as_ref()
        .is_some_and(SwitchValues::sets_a_switch);
    let ask_lead = !req.skip_lead_defaults && wants(&req.lead_defaults, switches_unset);
    let ask_context = wants(&req.context, context_unset);
    let revive = file.herdr_plugin.as_ref().and_then(|p| p.revive_on_startup);
    let ask_revive = wants(&req.revive_on_startup, revive.is_none());

    let context = match &req.context {
        Some(Some(flag)) => Some(context_flag(flag, &file)?),
        _ => None,
    };
    let revive_given = match &req.revive_on_startup {
        Some(Some(on)) => Some(config::switch(REVIVE_KEY, on)?),
        _ => None,
    };
    let mut term = tty.map(|tty| Terminal { tty, ended: false });
    let lead_list = match (&req.lead_defaults, &mut term) {
        (Some(Some(list)), _) => {
            let list = list.trim().to_string();
            let defaults = config::lead_defaults_after_set(config, &list)?;
            herd::refuse_breaking_lead_defaults(req.paths, &defaults)?;
            Some(list)
        }
        (_, Some(term)) if ask_lead => Some(ask_lead_defaults_until_accepted(
            term,
            req.paths,
            file.lead_defaults,
        )?),
        _ => None,
    };
    let mut lines = vec![];
    if config::rename_new_cards(config)? {
        lines.push(format!(
            "renamed [lead_defaults] new_cards to new_tasks in {}",
            config.display()
        ));
    }
    if let Some(list) = &lead_list {
        config::set_lead_defaults(config, list)?;
        lines.push(format!("set the lead defaults: {list}"));
    }
    if let Some(context) = context {
        lines.extend(write_context(config, &context)?);
    }
    if let Some(on) = revive_given {
        config::set(config, REVIVE_KEY, &on.to_string())?;
        lines.push(format!("set revive_on_startup: {on}"));
    }

    let Some(term) = &mut term else {
        let mut flags = vec![];
        if switches_unset && !req.skip_lead_defaults && !matches!(req.lead_defaults, Some(Some(_)))
        {
            flags.push(LEAD_FLAG);
        }
        if context_unset && !matches!(req.context, Some(Some(_))) {
            flags.push(CONTEXT_FLAG);
        }
        if revive.is_none() && revive_given.is_none() {
            flags.push(REVIVE_FLAG);
        }
        if !flags.is_empty() {
            lines.push(format!(
                "setup asked nothing (no terminal); set what's unset with {}",
                flags.join(" ")
            ));
        }
        return Ok(lines);
    };
    if ask_context {
        let context = ask_context_values(term, &file)?;
        lines.extend(write_context(config, &context)?);
    }
    if ask_revive {
        let on = ask_revive_on_startup(term, revive.unwrap_or(false))?;
        config::set(config, REVIVE_KEY, &on.to_string())?;
        lines.push(format!("set revive_on_startup: {on}"));
    }
    Ok(lines)
}

fn shepherd(file: &ConfigFile) -> Option<Limit> {
    file.shepherd.as_ref().and_then(|s| s.context_limit)
}

fn cap(window: u64) -> u64 {
    window / 5 * 4
}

fn over_cap(limit: Limit, window: u64) -> Option<String> {
    limit.over_cap(window).then(|| {
        let cap = cap(window);
        let accepted = if cap < MIN_TOKENS {
            "80% or less".to_string()
        } else {
            format!("{cap} or 80% or less")
        };
        format!(
            "{limit} is over the cap of {cap}, 80% of the {window}-token window; give {accepted}, or a bigger window"
        )
    })
}

/// `text` as a token count config.toml can hold, so a window that's taken is
/// never refused once setup has begun writing.
fn window_tokens(key: &str, text: &str) -> Result<u64> {
    let window = context::tokens(key, text)?;
    config::as_i64(key, window)?;
    Ok(window)
}

/// `--context`'s `window=<n>,limit=<n>,shepherd=<n>`, any subset, each checked.
fn context_flag(flag: &str, file: &ConfigFile) -> Result<Limits> {
    let mut context = Limits::default();
    // A comma inside a value, as in `window=1,000,000`, is a separator, not the next name.
    let mut parts: Vec<String> = vec![];
    for piece in flag.split(',') {
        match parts.last_mut() {
            Some(last) if piece.starts_with(|c: char| c.is_ascii_digit()) => {
                last.push(',');
                last.push_str(piece);
            }
            _ => parts.push(piece.to_string()),
        }
    }
    for part in &parts {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        match name.trim() {
            "window" => context.window = Some(window_tokens("context_window", value)?),
            "limit" => context.limit = Some(context::limit("default_context_limit", value)?),
            "shepherd" => context.shepherd = Some(context::limit("shepherd.context_limit", value)?),
            other => bail!(
                "unknown --context name {other:?}: give window=<n>,limit=<n>,shepherd=<n>, any of them"
            ),
        }
    }
    let window = context
        .window
        .or(file.context_window)
        .unwrap_or(LARGEST_WINDOW);
    // A stored percentage runs at 80% at most, so only a stored token count can be over the new cap.
    let stored = |limit: Option<Limit>| limit.filter(|l| matches!(l, Limit::Tokens(_)));
    for (key, limit) in [
        (
            "default_context_limit",
            context.limit.or(stored(file.default_context_limit)),
        ),
        (
            "shepherd.context_limit",
            context.shepherd.or(stored(shepherd(file))),
        ),
    ] {
        if let Some(over) = limit.and_then(|limit| over_cap(limit, window)) {
            bail!("--context: {key} {over}");
        }
    }
    Ok(context)
}

fn write_context(config: &Path, context: &Limits) -> Result<Vec<String>> {
    let mut lines = vec![];
    for (key, value) in [
        ("context_window", context.window.map(Limit::Tokens)),
        ("default_context_limit", context.limit),
        ("shepherd.context_limit", context.shepherd),
    ] {
        if let Some(value) = value {
            config::set(config, key, &value.to_string())?;
            lines.push(format!("set {key} = {value}"));
        }
    }
    Ok(lines)
}

struct Terminal<'a> {
    tty: Tty<'a>,
    ended: bool,
}

impl Terminal<'_> {
    /// A line typed in answer to `question`. End of input counts as Enter
    /// for this question and every later one, since it may not come twice.
    fn answer(&mut self, question: &str) -> Result<String> {
        write!(self.tty.output, "{question}")?;
        self.tty.output.flush()?;
        if self.ended {
            writeln!(self.tty.output)?;
            return Ok(String::new());
        }
        let mut line = String::new();
        self.ended = self
            .tty
            .input
            .read_line(&mut line)
            .context("read the terminal")?
            == 0;
        Ok(line.trim().to_string())
    }

    fn say(&mut self, line: &str) -> Result<()> {
        Ok(writeln!(self.tty.output, "{line}")?)
    }
}

/// The lead defaults answered, asked again after each refusal with the refused
/// answers as the defaults. Input that ends once some were refused, whose
/// missing answers would count as Enter, gives the refusal instead.
fn ask_lead_defaults_until_accepted(
    term: &mut Terminal,
    paths: &Paths,
    mut current: Option<SwitchValues>,
) -> Result<String> {
    let mut refused: Option<String> = None;
    loop {
        let list = ask_lead_defaults(term, current.as_ref())?;
        if term.ended
            && let Some(refusal) = refused
        {
            bail!(refusal);
        }
        let defaults = config::lead_defaults_after_set(&herd::config_file(paths), &list)?;
        let Some(refusal) = herd::breaking_lead_defaults(paths, &defaults)? else {
            return Ok(list);
        };
        if term.ended {
            bail!(refusal);
        }
        term.say(&format!("  {refusal}"))?;
        term.say(
            "Asking again, with your answers as the defaults; Ctrl+D stops, changing nothing.",
        )?;
        refused = Some(refusal);
        current = Some(defaults);
    }
}

fn ask_lead_defaults(term: &mut Terminal, current: Option<&SwitchValues>) -> Result<String> {
    let current = current.map(|c| c.over(&Default::default()));
    term.say("Lead defaults: what a herd's lead may do on its own wherever its herd file's [lead] doesn't say. Off means the human does it.")?;
    let mut on = vec![];
    for (name, help) in SWITCH_HELP {
        let default = current
            .as_ref()
            .is_some_and(|c| c.named().contains(&(name, true)));
        let options = if default { "[Y/n]" } else { "[y/N]" };
        let yes = match term
            .answer(&format!("  {name}: {help}? {options} "))?
            .chars()
            .next()
        {
            Some('y' | 'Y') => true,
            Some('n' | 'N') => false,
            _ => default,
        };
        if yes {
            on.push(name);
        }
    }
    Ok(if on.is_empty() {
        "none".to_string()
    } else {
        on.join(",")
    })
}

fn ask_revive_on_startup(term: &mut Terminal, default: bool) -> Result<bool> {
    term.say("Startup revive: after herdr restores a session, alive leads' brokers start whatever you answer. On, loopherd also resumes the members herdr didn't bring back and prompts each lead to re-arm its watch, unasked.")?;
    let options = if default { "[Y/n]" } else { "[y/N]" };
    let question = format!(
        "  revive_on_startup: resume members and prompt leads when herdr starts? {options} "
    );
    Ok(match term.answer(&question)?.chars().next() {
        Some('y' | 'Y') => true,
        Some('n' | 'N') => false,
        _ => default,
    })
}

/// One value to ask until `parse` takes it and, when `capped`, it's under the
/// cap of `window`; Enter keeps `shown`, which comes to `kept` tokens.
struct Question<'a> {
    key: &'a str,
    help: &'a str,
    shown: Limit,
    kept: u64,
    window: u64,
    capped: bool,
    parse: fn(&str, &str) -> Result<Limit>,
}

/// The answer to `q` once it's valid, after saying what it comes to; `None` for Enter.
fn ask(term: &mut Terminal, q: Question) -> Result<Option<Limit>> {
    loop {
        let text = term.answer(&format!("  {}: {} [{}] ", q.key, q.help, q.shown))?;
        if text.is_empty() {
            term.say(&format!("  = {} tokens", grouped(q.kept)))?;
            return Ok(None);
        }
        let value = match (q.parse)(q.key, &text) {
            Ok(value) => value,
            Err(e) => {
                term.say(&format!("  {e:#}"))?;
                continue;
            }
        };
        if let Some(over) = q.capped.then(|| over_cap(value, q.window)).flatten() {
            term.say(&format!("  {over}"))?;
            continue;
        }
        let read = match value {
            Limit::Tokens(tokens) => format!("{} tokens", grouped(tokens)),
            Limit::Percent(percent) => format!(
                "{} tokens ({percent}% of {})",
                grouped(value.of(q.window).min(cap(q.window))),
                grouped(q.window)
            ),
        };
        term.say(&format!("  = {read}"))?;
        return Ok(Some(value));
    }
}

/// `n` with a comma between each group of three digits.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// How a limit shows at `window` and what it comes to: one over the cap as
/// the cap, an unset one as the tokens of [`DEFAULT_LIMIT`], or as 80% where
/// the cap in tokens is under [`MIN_TOKENS`], too few to save (D503).
fn shown_at(limit: Option<Limit>, window: u64) -> (Limit, u64) {
    let kept = limit
        .map_or(DEFAULT_LIMIT, |l| l.of(window))
        .min(cap(window));
    let shown = match limit {
        Some(Limit::Percent(percent)) => Limit::Percent(percent.min(80)),
        None if cap(window) < MIN_TOKENS => Limit::Percent(80),
        Some(Limit::Tokens(_)) | None => Limit::Tokens(kept),
    };
    (shown, kept)
}

fn ask_context_values(term: &mut Terminal, file: &ConfigFile) -> Result<Limits> {
    term.say("Handoffs: past its handoff limit, a member, lead or the shepherd writes a handoff and starts a fresh session. Give tokens as 250000, 250k or 1.5M, and a limit also as a percentage of the window like 65%. Enter keeps the value shown, saving default_context_limit while unset; the shepherd's, left unset, follows it.")?;
    // Unset, the window comes from each session's model.
    let window = match file.context_window {
        Some(current) => ask(
            term,
            Question {
                key: "context_window",
                help: "tokens in your model's context window; no limit goes over 80% of it",
                shown: Limit::Tokens(current),
                kept: current,
                window: current,
                capped: false,
                parse: |key, text| window_tokens(key, text).map(Limit::Tokens),
            },
        )?
        .map(|w| w.of(current)),
        None => {
            term.say(&format!("  The context window comes from each session's model; a percentage is of that, shown here for the largest, {}.", grouped(LARGEST_WINDOW)))?;
            None
        }
    };
    let effective_window = window.or(file.context_window).unwrap_or(LARGEST_WINDOW);
    let (shown, kept) = shown_at(file.default_context_limit, effective_window);
    let limit = ask(
        term,
        Question {
            key: "default_context_limit",
            help: "tokens a member or lead uses before handing off, unless its herd file sets its own",
            shown,
            kept,
            window: effective_window,
            capped: true,
            parse: context::limit,
        },
    )?
    .or(file.default_context_limit.is_none().then_some(shown));
    let effective_limit = limit.or(file.default_context_limit);
    let (shown, kept) = shown_at(shepherd(file).or(effective_limit), effective_window);
    let shepherd = ask(
        term,
        Question {
            key: "shepherd.context_limit",
            help: "tokens the shepherd uses before handing off",
            shown,
            kept,
            window: effective_window,
            capped: true,
            parse: context::limit,
        },
    )?;
    Ok(Limits {
        window,
        limit,
        shepherd,
    })
}
