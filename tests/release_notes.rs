//! Release notes: the publish step's notes arguments, and the template and
//! shipped notes the version-bump PR writes from.

mod fakes;

use std::fs;
use std::path::Path;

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
    let out = fakes::bash()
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

fn publish_step_script() -> String {
    let workflow = fs::read_to_string(format!("{REPO}/.github/workflows/release.yml")).unwrap();
    let mut lines = workflow
        .lines()
        .skip_while(|l| l.trim() != "- name: Publish");
    let run = lines
        .find(|l| l.trim() == "run: |")
        .expect("the Publish step has a run block");
    let run_indent = run.len() - run.trim_start().len();
    lines
        .take_while(|l| l.trim().is_empty() || l.len() - l.trim_start().len() > run_indent)
        .map(|l| format!("{}\n", l.trim_start()))
        .collect()
}

/// Runs the Publish step as Actions runs a step with no `shell:`, `bash -e`,
/// in `repo` with a `gh` that records its arguments.
fn run_publish_step(repo: &Path) -> (std::process::Output, Option<String>) {
    fs::create_dir_all(repo.join("dist")).unwrap();
    fs::write(repo.join("dist/loopherd.tar.gz"), "").unwrap();
    let script = format!(
        "gh() {{ printf '%s\\n' \"$@\" > gh-args; }}\n{}",
        publish_step_script()
    );
    let out = fakes::bash()
        .arg("-e")
        .arg("-c")
        .arg(script)
        .current_dir(repo)
        .env("GITHUB_REF_NAME", "v1.2.3")
        .output()
        .unwrap();
    (out, fs::read_to_string(repo.join("gh-args")).ok())
}

#[test]
fn the_publish_step_passes_the_scripts_notes_arguments_to_gh() {
    let repo = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo.path().join("scripts")).unwrap();
    fs::copy(NOTES_ARGS, repo.path().join("scripts/release-notes-args")).unwrap();
    fs::create_dir_all(repo.path().join("docs/release-notes")).unwrap();
    fs::write(repo.path().join("docs/release-notes/v1.2.3.md"), "notes").unwrap();
    let (out, gh_args) = run_publish_step(repo.path());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        gh_args.unwrap(),
        "release\ncreate\nv1.2.3\n--verify-tag\n--notes-file\ndocs/release-notes/v1.2.3.md\n--generate-notes\ndist/loopherd.tar.gz\n"
    );
}

#[test]
fn a_missing_notes_script_fails_the_publish_step_before_gh_runs() {
    let repo = tempfile::tempdir().unwrap();
    let (out, gh_args) = run_publish_step(repo.path());
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(gh_args, None, "gh ran without notes arguments");
}

#[test]
fn a_failing_notes_script_fails_the_publish_step_before_gh_runs() {
    let repo = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo.path().join("scripts")).unwrap();
    fs::write(
        repo.path().join("scripts/release-notes-args"),
        "#!/usr/bin/env bash\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = repo.path().join("scripts/release-notes-args");
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (out, gh_args) = run_publish_step(repo.path());
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(gh_args, None, "gh ran without notes arguments");
}
