#!/bin/sh
# curl -fsSL https://github.com/junderdo/loopherd/releases/latest/download/install.sh | sh
#
# Takes no options. Installs a released loopherd as ~/.local/bin/loopherd, its
# Claude hooks and skill, then, like scripts/install, offers the agent types,
# the mattpocock-skills plugin, allow rules for the shepherd's loopherd
# commands, and the herdr plugin and its key bindings, asking on /dev/tty,
# runs `loopherd setup`, prints a summary of what it chose, runs `loopherd
# doctor` and, last, names the next step.
# LOOPHERD_NO_SPLASH=1 skips the splash. LOOPHERD_UPDATE=1, set by `loopherd
# update`, also asks none of the offers, saying so: it refreshes only the agent
# types and allow rules loopherd installed and names the skills plugin's update, as
# `scripts/install --update` does. LOOPHERD_VERSION=vX.Y.Z pins a
# release; LOOPHERD_RELEASE_BASE replaces
# https://github.com/junderdo/loopherd/releases. Unless it does, the installed
# tag is recorded in <config dir>/install.toml for `loopherd update`.
# LOOPHERD_SETUP_RC=<file>, for scripts/install-test, is where setup's exit
# code goes, since a failed setup still leaves this script exiting 0.
set -eu

# A release's copy carries its tag, so it installs that release, not the latest.
release_tag=

supported="x86_64-unknown-linux-musl aarch64-unknown-linux-musl x86_64-apple-darwin aarch64-apple-darwin"

# Breaks at spaces to fit 80 columns; a longer word, such as a path, stays whole.
say() {
  printf 'install: %s\n' "$*" | awk '{
    line = $1
    for (i = 2; i <= NF; i++)
      if (length(line) + 1 + length($i) > 80) { print line; line = "  " $i } else line = line " " $i
    print line
  }'
}
die() {
  say "$*" >&2
  exit 1
}

target() {
  os=$(uname -s)
  arch=$(uname -m)
  case "$os" in
    Linux) os=unknown-linux-musl ;;
    Darwin) os=apple-darwin ;;
    *) die "no loopherd release for $os $arch; releases are built for: $supported" ;;
  esac
  case "$arch" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) die "no loopherd release for $(uname -s) $arch; releases are built for: $supported" ;;
  esac
  echo "$arch-$os"
}

# Lead defaults are asked by init, once a herd gets a lead. A pinned release
# from before --skip-lead-defaults refuses it as a usage error, exit 2; --help
# finds that out without running setup.
run_setup() {
  set -- --skip-lead-defaults
  "$bin_dir/loopherd" setup "$@" --help </dev/null >/dev/null 2>&1 || [ $? -ne 2 ] || set --
  # A release from before the sections ignores the variable.
  LOOPHERD_INSTALL_SECTIONS=$sections "$bin_dir/loopherd" setup "$@" </dev/null
}

# A pinned release from before install-summary refuses it as a usage error,
# exit 2; --help finds that out, and it then prints no summary.
print_summary() {
  "$bin_dir/loopherd" install-summary --help </dev/null >/dev/null 2>&1 || [ $? -ne 2 ] || return 0
  "$bin_dir/loopherd" install-summary --binary "$bin_dir/loopherd" --release "$tag" \
    --extras "$work/extras-summary" </dev/null
}

need_tools() {
  if command -v curl >/dev/null; then
    fetch=curl
  elif command -v wget >/dev/null; then
    fetch=wget
  else
    die "needs curl or wget; install one first"
  fi
  command -v tar >/dev/null || die "needs tar; install it first"
  if command -v sha256sum >/dev/null; then
    sha256="sha256sum"
  elif command -v shasum >/dev/null; then
    sha256="shasum -a 256"
  else
    die "needs sha256sum or shasum to check the download; install one first"
  fi
}

download() {
  case "$fetch" in
    curl) curl -fsSL -o "$2" "$1" ;;
    wget) wget -q -O "$2" "$1" ;;
  esac || die "could not download $1"
}

verify() {
  expected=$(awk -v f="$2" '$2 == f || $2 == "*" f { print $1; exit }' "$1/SHA256SUMS")
  [ -n "$expected" ] || die "SHA256SUMS lists no $2"
  # shellcheck disable=SC2086 # $sha256 is a command and its flags.
  actual=$(cd "$1" && $sha256 "$2" | awk '{ print $1 }')
  [ "$expected" = "$actual" ] ||
    die "checksum mismatch for $2 (expected $expected, got $actual); installed nothing"
}

# Usage: installed_tag <tag or empty for the latest>. Prints the installed
# release's tag, empty when the binary doesn't say.
installed_tag() {
  tag=$1
  [ -n "$tag" ] || tag=$("$bin_dir/loopherd" --version </dev/null | awk '{ print $2 }')
  case "$tag" in
    "" | v*) ;;
    *) tag=v$tag ;;
  esac
  echo "$tag"
}

# Usage: record_install <tag>.
record_install() {
  [ -z "${LOOPHERD_RELEASE_BASE:-}" ] || return 0
  tag=$1
  [ -n "$tag" ] || return 0
  config=${LOOPHERD_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/loopherd}
  mkdir -p "$config" &&
    printf 'kind = "release"\ntag = "%s"\n' "$tag" >"$config/install.toml.tmp" &&
    mv -f "$config/install.toml.tmp" "$config/install.toml"
}

# After a failed record_install: an older record left behind would have update act on the wrong install.
unrecord_install() {
  rm -f "$config/install.toml" 2>/dev/null || :
  if [ -e "$config/install.toml" ]; then
    say "couldn't record the install in $config/install.toml, which still names an earlier install that loopherd update would act on; fix the permissions on $config and run this installer again"
  else
    say "couldn't record the install in $config/install.toml; loopherd update will refuse"
  fi
}

warn_missing() {
  for tool in herdr claude; do
    command -v "$tool" >/dev/null || say "warning: $tool isn't on PATH; loopherd needs it to run a herd"
  done
  case ":$PATH:" in
    *":$bin_dir:"*) ;;
    *) say "warning: $bin_dir isn't on PATH; add it to run loopherd by name" ;;
  esac
}

# Usage: run_extras splash|offers. Reads answers from the terminal: under
# `curl | sh` stdin is this script. Sets sections, for setup, to what the offers
# printed on a terminal: asked, or the tool they lacked.
sections=
run_extras() {
  updating=
  [ "${LOOPHERD_UPDATE:-}" != 1 ] || updating=1
  case "$1" in
    splash) [ "${LOOPHERD_NO_SPLASH:-}" != 1 ] && [ -z "$updating" ] || return 0 ;;
  esac
  extras="$work/scripts/install-extras"
  if [ ! -f "$extras" ]; then
    [ "$1" = splash ] || say "this release ships no extras to offer; scripts/install from a checkout offers them"
    return 0
  fi
  if ! command -v bash >/dev/null; then
    [ "$1" = splash ] || say "skipped the extras: they need bash"
    [ -n "$updating" ] || sections=bash
    return 0
  fi
  tty=/dev/null
  # Opening, not -r: without a controlling terminal /dev/tty exists but won't open.
  if (: </dev/tty) 2>/dev/null; then tty=/dev/tty; fi
  if [ "$1" = splash ]; then
    bash "$extras" splash <"$tty"
  elif [ -n "$updating" ]; then
    bash "$extras" offers update update no no update "$bin_dir/loopherd" <"$tty" ||
      say "an extra failed to update (said above); the rest of the install is unaffected"
  else
    [ "$tty" = /dev/null ] || sections=asked
    LOOPHERD_EXTRAS_NO_TERMINAL="run this installer again in a terminal to be asked" \
      LOOPHERD_EXTRAS_RELEASE=$tag LOOPHERD_EXTRAS_SUMMARY="$work/extras-summary" bash "$extras" offers ask ask ask ask ask "$bin_dir/loopherd" <"$tty" ||
      say "an extra failed to install (said above); the rest of the install is unaffected"
  fi
}

# Called on the last line, so `curl | sh` runs nothing from a cut-off download.
main() {
  [ "$#" -eq 0 ] || die "takes no options; it asks about each extra as it installs"
  # A variable left in a shell would otherwise hide a fresh install's offers silently.
  [ "${LOOPHERD_UPDATE:-}" != 1 ] ||
    say "updating without offering the extras (LOOPHERD_UPDATE=1); for a fresh install's offers, run without it"
  need_tools
  target=$(target)
  base=${LOOPHERD_RELEASE_BASE:-https://github.com/junderdo/loopherd/releases}
  version=${LOOPHERD_VERSION:-$release_tag}
  case "$version" in
    "") url="$base/latest/download" ;;
    v*) url="$base/download/$version" ;;
    *) url="$base/download/v$version" ;;
  esac
  tarball="loopherd-$target.tar.gz"
  bin_dir="$HOME/.local/bin"

  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  # dash runs no EXIT trap on a signal, so Ctrl-C at a question would leave $work.
  trap 'exit 130' INT
  trap 'exit 143' TERM
  say "downloading $tarball from $url"
  download "$url/$tarball" "$work/$tarball"
  download "$url/SHA256SUMS" "$work/SHA256SUMS"
  verify "$work" "$tarball"
  tar -xzf "$work/$tarball" -C "$work" || die "could not unpack $tarball"
  [ -f "$work/loopherd" ] || die "$tarball holds no loopherd"
  run_extras splash || exit

  mkdir -p "$bin_dir"
  # An unchanged binary keeps its file, whose dev/ino brokers and doctor follow to spot a new one.
  if [ -x "$bin_dir/loopherd" ] && command -v cmp >/dev/null && cmp -s "$work/loopherd" "$bin_dir/loopherd"; then
    say "$bin_dir/loopherd is unchanged"
  else
    tmp=$(mktemp "$bin_dir/.loopherd.XXXXXX")
    trap 'rm -rf "$work" "$tmp"' EXIT
    cp "$work/loopherd" "$tmp"
    chmod 755 "$tmp"
    # A rename, so a running loopherd or a hook mid-call never sees a half-copied file.
    mv -f "$tmp" "$bin_dir/loopherd"
    say "installed $bin_dir/loopherd"
  fi
  tag=$(installed_tag "$version")

  # </dev/null: under `curl | sh` stdin is this script. Setup reads /dev/tty.
  "$bin_dir/loopherd" install-hook </dev/null
  run_extras offers
  # Only once the hooks are in, so a failed install leaves the old record and update retries it.
  record_install "$tag" || unrecord_install
  setup_rc=0
  run_setup || setup_rc=$?
  [ -z "${LOOPHERD_SETUP_RC:-}" ] || echo "$setup_rc" >"$LOOPHERD_SETUP_RC"
  [ "$setup_rc" -eq 0 ] || say "setup failed; run loopherd setup once config.toml is fixed"

  warn_missing
  # An update offers no extras, so the summary says none were offered.
  print_summary || say "couldn't print the summary"
  echo
  # herdr may not be started yet, so a doctor failure is shown but doesn't fail the install.
  "$bin_dir/loopherd" doctor </dev/null || true
  printf '\nNext: loopherd start\n'
}

main "$@"
