//! Which branch a checkout in git's reftable ref format is on.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result, bail};

use crate::report::plain_file_to_read;

/// The most ref bytes read for one checkout.
const TABLES_MAX: u64 = 32 << 20;

/// How often to read the tables again when git replaces them mid-read.
const READS: usize = 3;

/// The ref the `HEAD` of `git_dir` names, or `None` when it holds a commit.
/// git reads copies of the ref files in a scratch repo: one opened in place
/// could be a FIFO, which git would block on.
pub(crate) fn head(git_dir: &Path) -> Result<Option<String>> {
    let scratch = tempfile::tempdir().context("make a dir to copy refs to")?;
    let format = copy_tables(&git_dir.join("reftable"), &scratch.path().join("reftable"))?;
    lay_out_repo(scratch.path(), format).context("lay out a repo to read refs in")?;
    symbolic_head(scratch.path())
        .with_context(|| format!("read HEAD from {}", git_dir.join("reftable").display()))
}

fn copy_tables(from: &Path, to: &Path) -> Result<&'static str> {
    let mut read = read_tables(from);
    for _ in 1..READS {
        if read.is_ok() {
            break;
        }
        read = read_tables(from);
    }
    let tables = read?;
    std::fs::create_dir(to).context("copy refs")?;
    let mut list = String::new();
    for (name, bytes) in &tables {
        std::fs::write(to.join(name), bytes).context("copy refs")?;
        list += &format!("{name}\n");
    }
    std::fs::write(to.join("tables.list"), list).context("copy refs")?;
    let sha256 = tables.iter().any(|(_, bytes)| is_sha256(bytes));
    Ok(if sha256 { "sha256" } else { "sha1" })
}

/// Each table `dir`'s `tables.list` names, oldest first, with its bytes.
fn read_tables(dir: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut left = TABLES_MAX;
    let list = String::from_utf8(read_plain(&dir.join("tables.list"), &mut left)?)
        .with_context(|| format!("read {}", dir.join("tables.list").display()))?;
    list.lines()
        .map(|name| {
            if !is_table_name(name) {
                bail!("{} names a file git wouldn't", dir.display());
            }
            Ok((name.to_string(), read_plain(&dir.join(name), &mut left)?))
        })
        .collect()
}

/// `file`'s bytes, taken off `left`; fails past it or when `file` isn't plain.
fn read_plain(file: &Path, left: &mut u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    plain_file_to_read(file)
        .and_then(|opened| opened.take(*left + 1).read_to_end(&mut bytes))
        .with_context(|| format!("read {}", file.display()))?;
    *left = left
        .checked_sub(bytes.len() as u64)
        .with_context(|| format!("{} is over {TABLES_MAX} bytes of refs", file.display()))?;
    Ok(bytes)
}

fn is_table_name(name: &str) -> bool {
    name.ends_with(".ref")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// Whether a table's header says so: version 2, with the hash id `s256`.
fn is_sha256(table: &[u8]) -> bool {
    table.get(4) == Some(&2) && table.get(24..28) == Some(b"s256")
}

fn lay_out_repo(dir: &Path, object_format: &str) -> std::io::Result<()> {
    std::fs::create_dir(dir.join("objects"))?;
    std::fs::create_dir(dir.join("refs"))?;
    std::fs::write(dir.join("HEAD"), "ref: refs/heads/.invalid\n")?;
    std::fs::write(
        dir.join("config"),
        format!(
            "[core]\n\trepositoryformatversion = 1\n\tbare = true\n\
             [extensions]\n\trefStorage = reftable\n\tobjectFormat = {object_format}\n"
        ),
    )
}

/// What `HEAD` names; `git symbolic-ref` fails alike when it holds a commit
/// and when there is none, so the second asks whether it exists.
fn symbolic_head(repo: &Path) -> Result<Option<String>> {
    let named = git(repo, &["symbolic-ref", "--quiet", "HEAD"])?;
    if named.status.success() {
        return Ok(Some(String::from_utf8_lossy(&named.stdout).trim().into()));
    }
    let exists = git(repo, &["show-ref", "--exists", "HEAD"])?;
    if named.status.code() == Some(1) && exists.status.success() {
        return Ok(None);
    }
    let said = [named.stderr, exists.stderr].concat();
    bail!("git: {}", String::from_utf8_lossy(&said).trim())
}

fn git(repo: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_DIR", repo)
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .context("run git")
}
