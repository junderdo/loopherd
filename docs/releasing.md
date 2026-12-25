# Releasing

loopherd follows SemVer from `v0.1.0`. Below 1.0:

- **Minor** (0.1 → 0.2) for a change that breaks an existing setup: a herd
  file, `config.toml`, ledger or mailbox format that needs migrating; a
  renamed or removed command or flag; a hook protocol change that needs
  `loopherd install-hook` run again.
- **Patch** for everything else.

1.0 comes once the one-line install is live, `loopherd init` and
`loopherd setup` are done, and the herd file and `config.toml` formats are
supported with migrations.

## Cutting a release

1. Check that `README.md` and the user docs (`docs/install.md`,
   `docs/setup.md`, `docs/tour.md`, `docs/authority.md`,
   `docs/getting-started.md`, `docs/herd-file.md` and `docs/runbook.md`)
   cover the release's user-facing changes; fix any gap in its own PR first.
   If `loopherd view` looks different, retake its screenshots
   ([screenshots.md](screenshots.md)).
2. Open a PR that bumps `version` in `Cargo.toml` (and `Cargo.lock` with
   it: `cargo build` updates it) and in `herdr-plugin/herdr-plugin.toml`
   and `herdr-plugin-windows/herdr-plugin.toml`. Write the release's notes
   in `docs/release-notes/v<version>.md`, starting from
   `docs/release-notes-template.md` and deleting its instruction comments and
   any section that doesn't apply. Merge it.
3. Tag the merge commit and push the tag:

   ```bash
   git fetch origin
   git tag v0.2.0 <merge commit>
   git push origin v0.2.0
   ```

4. `.github/workflows/release.yml` checks the tag matches `Cargo.toml`, runs
   its checks (`cargo fmt --check`, `cargo clippy`, `cargo test`,
   `shellcheck` on `scripts/install.sh`, `scripts/stamp-release` and
   `scripts/install-test`, and a parse of `scripts/install.ps1`) while it
   builds `loopherd` for x86_64 and aarch64 Linux (static musl) and macOS
   and for x86_64 Windows, and publishes a GitHub Release with:
   - `loopherd-<target>.tar.gz` per target: the binary, plus
     `scripts/install-extras` and what it runs (the splash, the offers,
     `agents/`, `herdr-plugin/herdr-plugin.toml`), so `install.sh` offers
     what `scripts/install` does,
   - `loopherd-x86_64-pc-windows-msvc.zip`: `loopherd.exe` with the same
     scripts and `agents/`, and `herdr-plugin-windows/herdr-plugin.toml` in
     place of `herdr-plugin/`, for `install.ps1`, packed by
     `scripts/package-windows.ps1`, which PR CI's Windows tests also run,
   - `SHA256SUMS`,
   - `install.sh` and `install.ps1`, stamped with the tag so each installs
     that release.

   `scripts/stamp-release` writes `SHA256SUMS` and stamps the installers,
   for `publish` and `install-test` alike.

5. Before `publish`, `install-test` (D275) installs those exact files on
   machines with nothing installed. Each job serves `dist/` over local HTTP
   and runs `scripts/install-test`, which runs the stamped installer with
   `LOOPHERD_RELEASE_BASE` pointing there: `install.sh` (`curl | sh`) in fresh
   `debian:stable-slim` and `alpine` containers and on a macOS runner,
   `install.ps1` (`irm | iex`) on a Windows runner. Each machine runs it
   twice, in jobs of their own:
   - **piped**, with no terminal: every offer is skipped;
   - **pty**, on a terminal (`script` on Unix, a ConPTY pseudoconsole
     through `pywinpty` on Windows) pressing Enter every second: the herdr
     plugin and mattpocock-skills offers take yes, the others no.

   Windows's piped run has a hidden console, with stdin from `NUL`; setup
   counts that as no terminal (D447).

   Each run checks the installer exits 0, `loopherd --version` names the
   tag, the Stop and SessionStart hooks are in Claude's `settings.json`,
   `loopherd setup` exited 0 (the installer still exits 0 when it fails, so
   it writes setup's code to the file `LOOPHERD_SETUP_RC` names) and the
   installer didn't print `setup failed`, and the summary is printed with
   the extras' answers. The pty run also checks that setup asked its
   questions, and the piped run that it asked none.
   `herdr` and `claude` are stubs that log their calls, so the offers that
   need them run, and the pty run checks they were asked to install the
   plugins. Doctor's herdr and Claude failures are expected and fail nothing. A failure in any job stops
   the release: nothing is published. The containers get only what the
   installer and its offers need (`curl`, `jq`, `bash`, and `script` on
   alpine).

6. Its last job, `site`, sends junderdo.dev a `loopherd-release`
   repository_dispatch, and the site redeploys against the new release. It
   authenticates with the `SITE_DISPATCH_TOKEN` Actions secret. If it fails,
   the Release is already published and stays; fix the cause (usually an
   expired token) and rerun that job alone with **Re-run failed jobs** on
   the run, or `gh run rerun <run id> --failed`. Re-running all jobs would
   fail at `publish`, since the Release exists.

Each release's notes are the written notes in `docs/release-notes/v<version>.md`
above GitHub's generated list of PR titles, which `scripts/release-notes-args`
passes to `gh release create`. A tag without that file publishes with the
generated list alone. There is no `CHANGELOG.md`. A tag that fails the workflow publishes nothing; fix
on main, delete the tag, and tag again.

## A dry run

Running `release` by hand (**Run workflow** on the Actions tab, or
`gh workflow run release.yml --ref <branch>`) runs the checks, the builds and
`install-test` for `Cargo.toml`'s version, from any branch, and publishes
nothing: `publish` and `site` run only for a pushed tag. Its builds tag their
own checkout with `v<version>`, so they print the bare version as the tag's
would. Use it to try a change to the workflow, the packaging or the
installers before tagging.

## Versions in builds

`loopherd --version` prints the bare version for a clean build of its
`v<version>` tag, and the version plus the short commit for any other build
from git (`loopherd 0.1.0 (ea71305)`, `-dirty` with uncommitted changes).
A build with no git prints the bare version.

## Rust toolchain

`rust-toolchain.toml` pins the compiler for local builds and the release
workflow alike, so a newer runner image can't fail a tag on a lint main
never saw. Bump it in its own PR, with the release checks passing on the new version.
