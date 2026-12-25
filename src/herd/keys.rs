//! The herd-file keys `loopherd herd set --help` lists. A test holds the list
//! to the structs a herd file parses into, so the two can't drift.

use std::fmt::Write;

/// One table's keys, under the heading the help gives them.
struct Group {
    heading: &'static str,
    /// What a key's dotted path starts with.
    table: &'static str,
    keys: &'static [Key],
}

/// A key's name in its table, its TOML type and what it does.
type Key = (&'static str, &'static str, &'static str);

const STRING: &str = "string";
const STRINGS: &str = "array of strings";
const INTEGER: &str = "integer";
const BOOLEAN: &str = "boolean";
const LIMIT: &str = "integer or string";

const GROUPS: [Group; 6] = [
    Group {
        heading: "Top level: the herd",
        table: "",
        keys: &[
            (
                "repo",
                STRING,
                "The main checkout; members get their trees beside it",
            ),
            (
                "default",
                BOOLEAN,
                "Whether the repo's tasks with no herd: label are this herd's; default false",
            ),
            (
                "keeper",
                STRING,
                "The person whose shepherd acts on this herd; default the authority's owner",
            ),
            (
                "shepherd",
                STRING,
                "The herd's shepherd is shepherd-<this>; unset, the default shepherd",
            ),
            (
                "gh_account",
                STRING,
                "The gh login {gh_account} fills with; unset, the first one a template's check names",
            ),
            (
                "workspace",
                STRING,
                "Label of the herdr workspace members' tabs open in; unset, the current one",
            ),
            (
                "args",
                STRINGS,
                "Claude args for every member, before a template's own; lead.args replace them for the lead",
            ),
            (
                "after_merge",
                STRINGS,
                "Shell commands feed runs in repo once a member's work merges",
            ),
            (
                "stalled_after",
                INTEGER,
                "Minutes a member may sit idle after a paused stop before a watch says it stalled; default 30",
            ),
            (
                "lock_wait_timeout",
                INTEGER,
                "Hours to wait on a Git LFS lock before a watch asks the human; default 24",
            ),
            (
                "declined",
                STRINGS,
                "Ids of the changes herd upgrade no longer offers this herd",
            ),
        ],
    },
    Group {
        heading: "[queue]: what feed starts",
        table: "queue.",
        keys: &[
            (
                "template",
                STRING,
                "The template every task runs; set this or templates",
            ),
            (
                "templates",
                STRINGS,
                "The templates a task's first word picks from; set this or template",
            ),
            (
                "source",
                STRING,
                "Shell command printing one ready task per line, its words the template's params",
            ),
            (
                "backlog",
                STRING,
                "Shell command printing one unready task per line, as <id> <title>",
            ),
            (
                "max",
                INTEGER,
                "How many members feed keeps running at once",
            ),
            (
                "low_at",
                INTEGER,
                "Claimable tasks at or below this are running low; default twice max",
            ),
            (
                "max_waiting",
                INTEGER,
                "Feed starts no member while this many wait on the lead; unset, it never holds",
            ),
        ],
    },
    Group {
        heading: "[template.<name>]: a kind of member, <name> being the template's",
        table: "template.<name>.",
        keys: &[
            (
                "params",
                STRINGS,
                "The words each task line carries, in order; each is a placeholder",
            ),
            (
                "name",
                STRING,
                "The member's name, such as {herd}-{number}; default the template's name and every param, joined by -",
            ),
            (
                "branch",
                STRING,
                "The branch its tree is cut on; set at most one of this and worktree",
            ),
            (
                "worktree",
                STRING,
                "Slug of a clone detached at the default branch, in place of branch",
            ),
            (
                "prompt",
                STRING,
                "The member's first message; set this or prompt_file",
            ),
            (
                "prompt_file",
                STRING,
                "File beside the herd file holding the prompt; set this or prompt",
            ),
            (
                "args",
                STRINGS,
                "Claude args for its members, after the herd's",
            ),
            (
                "done",
                STRING,
                "Shell command exiting 0 once the task is finished, so feed retires the member",
            ),
            (
                "merged",
                STRING,
                "Shell command exiting 0 once the work is merged; after_merge needs it",
            ),
            (
                "locks",
                STRING,
                "Shell command printing a task's card, whose locks: line names the Git LFS locks to take first",
            ),
            (
                "context_limit",
                LIMIT,
                "Tokens, or \"65%\" of the window, past which a member hands off; unset, config.toml's default_context_limit",
            ),
            (
                "attended",
                BOOLEAN,
                "Whether the human sits in its member's pane, which only add starts; default false",
            ),
            (
                "slot",
                BOOLEAN,
                "Whether its members count toward max; default true",
            ),
            (
                "fold",
                BOOLEAN,
                "Whether stats folds a member's released lives into one run; default false",
            ),
        ],
    },
    Group {
        heading: "[lead]: the herd's lead",
        table: "lead.",
        keys: &[
            (
                "prompt",
                STRING,
                "The lead's first message; set this or prompt_file",
            ),
            (
                "prompt_file",
                STRING,
                "File beside the herd file holding the prompt; set this or prompt",
            ),
            (
                "args",
                STRINGS,
                "Claude args for the lead; unset, the herd's args",
            ),
            (
                "review_rounds",
                INTEGER,
                "Review rounds on one PR before it asks the human; unset, [lead_defaults], then 3",
            ),
            (
                "regate_rounds",
                INTEGER,
                "Times land gates a PR again when its base moved meanwhile; unset, [lead_defaults], then 2",
            ),
            (
                "gate",
                STRINGS,
                "The checks loopherd gate runs on a PR's head merged with its base",
            ),
            (
                "context_limit",
                LIMIT,
                "Tokens, or \"65%\" of the window, past which it hands off; unset, config.toml's default_context_limit",
            ),
            (
                "merge_guard",
                STRING,
                "How it is kept from merging while merge is off: \"hook\" (default) or \"credentials\"",
            ),
            (
                "sandbox",
                STRING,
                "With no sandbox to run in: \"require\" (default) refuses to start it, \"prefer\" starts it anyway",
            ),
            (
                "unix_sockets",
                STRING,
                "\"all\" opens every Unix socket to its sandbox; unset, none",
            ),
            (
                "weaker_network_isolation",
                BOOLEAN,
                "Opens macOS's certificate service to its sandbox, which gh needs there; default false",
            ),
            (
                "mcp_servers",
                STRINGS,
                "MCP servers from your own Claude config it gets, by name; default none",
            ),
        ],
    },
    Group {
        heading: "[lead] switches: what the lead may do without asking; one left unset falls back to [lead_defaults] in config.toml, then off",
        table: "lead.",
        keys: &[
            ("merge", BOOLEAN, "Merge a verified PR"),
            ("install", BOOLEAN, "Install loopherd and its hooks"),
            ("rebase", BOOLEAN, "Have a member rebase and force-push"),
            (
                "new_tasks",
                BOOLEAN,
                "Create follow-up tasks for minor or out-of-scope findings",
            ),
            (
                "design_escalation",
                BOOLEAN,
                "Settle a design question a member raises",
            ),
            (
                "blocked_dialogs",
                BOOLEAN,
                "Answer a member's blocking dialog",
            ),
            (
                "follow_ups_ready",
                BOOLEAN,
                "File a qualifying follow-up ready to claim; needs new_tasks",
            ),
        ],
    },
    Group {
        heading: "[worker]: every member but the lead",
        table: "worker.",
        keys: &[
            (
                "sandbox",
                STRING,
                "\"off\" (default); with no sandbox to run in, \"require\" refuses to start a worker, \"prefer\" starts it anyway",
            ),
            (
                "unix_sockets",
                STRING,
                "\"all\" opens every Unix socket to a worker's sandbox; unset, none",
            ),
            (
                "mcp_servers",
                STRINGS,
                "MCP servers from your own Claude config a sandboxed worker gets, by name; default none",
            ),
        ],
    },
];

/// Every key `herd set` can set, by table, for the end of its `--help`.
pub fn help() -> String {
    let mut text = String::new();
    for Group {
        heading,
        table,
        keys,
    } in &GROUPS
    {
        let width = |of: fn(&Key) -> &str| keys.iter().map(|k| of(k).len()).max().unwrap_or(0);
        let (path_width, kind_width) = (table.len() + width(|k| k.0), width(|k| k.1));
        let _ = writeln!(text, "{heading}");
        for (name, kind, about) in *keys {
            let path = format!("{table}{name}");
            let _ = writeln!(text, "  {path:path_width$}  {kind:kind_width$}  {about}");
        }
        text.push('\n');
    }
    text + "Keys in full: loopherd docs herd-file"
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::NonZeroU32;

    use toml::Value;

    use super::super::{HerdFile, LeadFile, MergeGuard, QueueFile, TemplateFile, WorkerFile};
    use super::*;
    use crate::context::Limit;
    use crate::sandbox::{SandboxMode, UnixSockets};
    use crate::worker_sandbox::WorkerSandbox;

    /// A herd file setting every field. No `..`, so a new field fails to
    /// compile here until it is filled, and then fails the test until listed.
    fn every_field() -> HerdFile {
        let text = || Some("x".to_string());
        let list = || vec!["x".to_string()];
        let template = TemplateFile {
            params: list(),
            name: text(),
            branch: text(),
            worktree: text(),
            prompt: text(),
            prompt_file: text(),
            args: list(),
            done: text(),
            merged: text(),
            locks: text(),
            context_limit: Some(Limit::Percent(65)),
            attended: true,
            slot: true,
            fold: true,
        };
        HerdFile {
            repo: "x".into(),
            default: true,
            keeper: text(),
            _gh_account: text(),
            shepherd: text(),
            workspace: text(),
            args: list(),
            template: BTreeMap::from([("<name>".to_string(), template)]),
            queue: Some(QueueFile {
                template: text(),
                templates: Some(list()),
                source: "x".into(),
                backlog: text(),
                max: 1,
                low_at: Some(1),
                max_waiting: Some(1),
            }),
            lead: Some(LeadFile {
                prompt: text(),
                prompt_file: text(),
                args: Some(list()),
                merge: Some(true),
                install: Some(true),
                rebase: Some(true),
                new_tasks: Some(true),
                design_escalation: Some(true),
                blocked_dialogs: Some(true),
                follow_ups_ready: Some(true),
                review_rounds: NonZeroU32::new(1),
                regate_rounds: Some(1),
                context_limit: Some(Limit::Tokens(100_000)),
                merge_guard: MergeGuard::Credentials,
                sandbox: SandboxMode::Prefer,
                mcp_servers: list(),
                unix_sockets: Some(UnixSockets::All),
                weaker_network_isolation: true,
                gate: list(),
            }),
            worker: Some(WorkerFile {
                sandbox: WorkerSandbox::Require,
                unix_sockets: Some(UnixSockets::All),
                mcp_servers: list(),
            }),
            after_merge: list(),
            stalled_after: Some(1),
            lock_wait_timeout: Some(1),
            declined: list(),
        }
    }

    /// Each key set under `value`, by dotted path, with its TOML type.
    fn keys_of(value: &Value, path: &str) -> Vec<(String, String)> {
        let kind = match value {
            Value::Table(table) => {
                return table
                    .iter()
                    .flat_map(|(key, value)| match path {
                        "" => keys_of(value, key),
                        _ => keys_of(value, &format!("{path}.{key}")),
                    })
                    .collect();
            }
            Value::Array(items) => {
                assert!(items.iter().all(Value::is_str), "{path}: {items:?}");
                "array of strings"
            }
            other => other.type_str(),
        };
        vec![(path.to_string(), kind.to_string())]
    }

    #[test]
    fn the_help_lists_exactly_the_keys_a_herd_file_can_hold() {
        let mut held = keys_of(&Value::try_from(every_field()).unwrap(), "");
        held.sort();

        // A listed key is an indented `path  type  description` row.
        let help = help();
        let mut listed: Vec<(&str, &str, &str)> = help
            .lines()
            .filter_map(|line| line.strip_prefix("  "))
            .map(|row| {
                let mut cells = row
                    .split("  ")
                    .map(str::trim)
                    .filter(|cell| !cell.is_empty());
                let mut cell = || cells.next().unwrap_or_else(|| panic!("short row: {row}"));
                (cell(), cell(), cell())
            })
            .collect();
        listed.sort();

        let held_paths: Vec<&str> = held.iter().map(|(path, _)| path.as_str()).collect();
        let listed_paths: Vec<&str> = listed.iter().map(|(path, ..)| *path).collect();
        assert_eq!(listed_paths, held_paths);
        for ((path, held), (_, listed, _)) in held.iter().zip(&listed) {
            assert!(
                listed == held || listed.split(" or ").any(|kind| kind == held),
                "{path} is listed as {listed}, but holds {held}"
            );
        }
    }
}
