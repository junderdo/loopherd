//! Release notes: the publish step's notes arguments, and the template and
//! shipped notes the version-bump PR writes from.

use std::fs;
use std::path::Path;
use std::process::Command;

const REPO: &str = env!("CARGO_MANIFEST_DIR");
const NOTES_ARGS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/release-notes-args");
const TEMPLATE: &str = "docs/release-notes-template.md";
const SECTIONS: [&str; 5] = [
    "## Highlights",
    "## Upgrading",
    "## Breaking changes",
    "## Platform notes",
    "## Known issues",
];

fn notes_args(cwd: &Path, tag: &str) -> Vec<String> {
    let out = Command::new("bash")
        .arg(NOTES_ARGS)
        .arg(tag)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_tag_with_a_notes_file_puts_it_above_the_generated_list() {
    let repo = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo.path().join("docs/release-notes")).unwrap();
    fs::write(repo.path().join("docs/release-notes/v1.2.3.md"), "notes").unwrap();
    assert_eq!(
        notes_args(repo.path(), "v1.2.3"),
        [
            "--notes-file",
            "docs/release-notes/v1.2.3.md",
            "--generate-notes"
        ],
    );
}

#[test]
fn a_tag_without_a_notes_file_still_publishes_with_the_generated_list() {
    let repo = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo.path().join("docs/release-notes")).unwrap();
    fs::write(repo.path().join("docs/release-notes/v1.2.2.md"), "notes").unwrap();
    assert_eq!(notes_args(repo.path(), "v1.2.3"), ["--generate-notes"]);
}

#[test]
fn the_publish_step_takes_its_notes_arguments_from_the_script() {
    let workflow = fs::read_to_string(format!("{REPO}/.github/workflows/release.yml")).unwrap();
    assert!(
        workflow.contains("scripts/release-notes-args"),
        "release.yml's publish step must use the script"
    );
    assert!(!workflow.contains("--generate-notes dist/*"), "{workflow}");
}

#[test]
fn the_template_has_each_section_with_an_instruction() {
    let template = fs::read_to_string(format!("{REPO}/{TEMPLATE}")).unwrap();
    let mut rest = template.as_str();
    for section in SECTIONS {
        let at = rest
            .find(section)
            .unwrap_or_else(|| panic!("missing {section}:\n{template}"));
        let body = &rest[at + section.len()..];
        let instruction = body.lines().skip(1).find(|l| !l.trim().is_empty());
        assert!(
            instruction.is_some_and(|l| !l.starts_with("## ")),
            "{section} has no instruction:\n{template}"
        );
        rest = body;
    }
}

#[test]
fn the_v0_2_9_notes_are_the_published_text_above_the_generated_list() {
    let notes = fs::read_to_string(format!("{REPO}/docs/release-notes/v0.2.9.md")).unwrap();
    assert!(notes.starts_with("## Highlights"), "{notes}");
    assert!(!notes.contains("What's Changed"), "{notes}");
    assert!(
        !notes.contains("https://github.com/junderdo/loopherd/pull/"),
        "{notes}"
    );
}
