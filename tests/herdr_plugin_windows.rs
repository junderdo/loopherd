//! The Windows herdr plugin in `herdr-plugin-windows/`: the Unix plugin's
//! manifest with each command run as `loopherd` argv (D281).

use std::fs;
use std::path::Path;

mod no_herdr;

fn manifest(dir: &str) -> toml::Table {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(dir)
        .join("herdr-plugin.toml");
    fs::read_to_string(path).unwrap().parse().unwrap()
}

fn unix() -> toml::Table {
    manifest("herdr-plugin")
}

fn windows() -> toml::Table {
    manifest("herdr-plugin-windows")
}

fn strings(value: &toml::Value) -> Vec<&str> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

/// The manifest with `platforms` and every entry's `command` taken out.
fn without_commands(mut m: toml::Table) -> toml::Table {
    m.remove("platforms");
    for (_, value) in m.iter_mut() {
        let Some(items) = value.as_array_mut() else {
            continue;
        };
        for item in items.iter_mut().filter_map(|i| i.as_table_mut()) {
            item.remove("command");
        }
    }
    m
}

/// Every entry's `<kind>.<id or on>` and command, in manifest order.
fn commands(m: &toml::Table) -> Vec<(String, Vec<&str>)> {
    let mut found = vec![];
    for (key, value) in m {
        let Some(items) = value.as_array() else {
            continue;
        };
        for item in items.iter().filter_map(|i| i.as_table()) {
            if let Some(command) = item.get("command") {
                let id = item
                    .get("id")
                    .or_else(|| item.get("on"))
                    .and_then(|i| i.as_str())
                    .unwrap_or("");
                found.push((format!("{key}.{id}"), strings(command)));
            }
        }
    }
    found
}

#[test]
fn the_windows_manifest_matches_the_unix_one_in_all_but_commands_and_platforms() {
    assert_eq!(without_commands(windows()), without_commands(unix()));
}

#[test]
fn the_windows_manifest_is_for_windows_only() {
    assert_eq!(strings(&windows()["platforms"]), ["windows"]);
}

/// The Unix view action runs `open-view.sh`, which asks herdr for the
/// popup; on Windows loopherd asks.
#[test]
fn every_windows_command_runs_loopherd_with_the_unix_wrappers_arguments() {
    let unix = unix();
    let windows = windows();
    let unix: Vec<_> = commands(&unix)
        .into_iter()
        .map(|(id, command)| match command.as_slice() {
            ["sh", "loopherd.sh", args @ ..] => (id, args.to_vec()),
            ["sh", "open-view.sh"] => (id, vec!["view", "--in-popup"]),
            _ => panic!("{id}: {command:?}"),
        })
        .collect();
    let windows: Vec<_> = commands(&windows)
        .into_iter()
        .map(|(id, command)| match command.as_slice() {
            ["loopherd", args @ ..] => (id, args.to_vec()),
            _ => panic!("{id}: {command:?}"),
        })
        .collect();
    assert_eq!(windows, unix);
}
