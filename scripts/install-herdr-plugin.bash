# Sourced by scripts/install-extras: offers loopherd's herdr plugin, which herdr
# registers without touching the human's herdr config (docs/decisions/D126.md).

# herdr refuses one manifest for both, so Windows has its own (docs/decisions/D281.md).
case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) herdr_plugin_dir=herdr-plugin-windows ;;
  *) herdr_plugin_dir=herdr-plugin ;;
esac
herdr_plugin_source=junderdo/loopherd/$herdr_plugin_dir
# Long enough for herdr to clone the plugin from GitHub.
herdr_plugin_timeout=300

# Usage: offer_herdr_plugin <ask|yes|no> <the checkout's herdr-plugin.toml> <--settings file, or empty>
# Never fails: the plugin is optional, so a failed install is only reported.
# LOOPHERD_EXTRAS_RELEASE names the release tag being installed, whose plugin it installs.
offer_herdr_plugin() {
  local want=$1 manifest=$2 settings=$3 ours listed version kind root github answer
  local release=${LOOPHERD_EXTRAS_RELEASE:-} from="this checkout"
  [[ "$want" != no ]] || return 0
  [[ -z "$release" ]] || from="this release"
  # herdr installs over a GitHub plugin in place, so no uninstall first.
  herdr_plugin_reinstall="herdr plugin install $herdr_plugin_source${release:+ --ref $release}"
  if [[ -n "$settings" ]]; then
    # herdr plugins are global to the user, so a test or manual run must not install one.
    echo "skipped loopherd's herdr plugin: a --settings run never installs it"
    return 0
  fi
  # Without a terminal, whatever stops the offer early, the skip says how to add it.
  herdr_plugin_no_terminal=
  [[ "$want" != ask || -t 0 ]] || herdr_plugin_no_terminal=1
  ours=$(sed -n 's/^version *= *"\(.*\)"/\1/p' "$manifest" 2>/dev/null | head -n 1) || ours=
  if [[ -z "$ours" ]]; then
    herdr_plugin_skip "no version in $manifest"
    return 0
  fi
  if ! command -v herdr >/dev/null; then
    herdr_plugin_skip "no herdr on PATH"
    return 0
  fi
  if ! listed=$(list_herdr_plugin); then
    herdr_plugin_skip "herdr couldn't list its plugins (herdr plugin list --plugin loopherd)"
    return 0
  fi
  # Not tab: read collapses runs of whitespace separators, shifting an empty field.
  IFS=$'\x1f' read -r version kind root github <<<"$listed"
  [[ -z "$listed" ]] || { herdr_plugin_installed=1; record_extra herdr-plugin yes; }
  if [[ "$version" == "$ours" ]]; then
    echo "loopherd's herdr plugin $version is already installed; left as is"
    return 0
  fi
  if [[ "$kind" == local ]]; then
    echo "loopherd's herdr plugin is linked from $root; left as is"
    return 0
  fi
  # GitHub owner and repo names are case-insensitive, and herdr keeps them as typed;
  # the subdir is a path in the repo, so it matches exactly.
  local owner_repo
  owner_repo=$(printf '%s' "${github%/*}" | tr '[:upper:]' '[:lower:]')
  if [[ "$kind" == github && ("$owner_repo" != "${herdr_plugin_source%/*}" ||
    "${github##*/}" != "${herdr_plugin_source##*/}") ]]; then
    echo "loopherd's herdr plugin is installed from $github; left as is"
    return 0
  fi
  if [[ -n "$version" && "$(printf '%s\n' "$version" "$ours" | sort -V | tail -n 1)" == "$version" ]]; then
    echo "loopherd's herdr plugin $version is newer than $from's $ours; left as is"
    return 0
  fi
  local at_ref=
  if [[ -n "$release" ]]; then
    local install_help
    install_help=$(herdr plugin install --help </dev/null 2>/dev/null) || install_help=
    [[ "$install_help" != *--ref* ]] || at_ref=1
  fi
  if [[ -n "$version" && -z "$at_ref" ]] && ! herdr_has_plugin_update; then
    local herdr_says
    herdr_says=$(herdr --version </dev/null 2>/dev/null) || herdr_says=
    herdr_says=${herdr_says%%$'\n'*} # not head: see herdr_below_minimum
    echo "loopherd's herdr plugin $version is older than $from's $ours, and ${herdr_says:-this herdr} has no plugin update (0.9.4 or later); reinstall it by hand: $herdr_plugin_reinstall"
    return 0
  fi
  if [[ -n "$herdr_plugin_no_terminal" ]]; then
    if [[ -n "$version" ]]; then
      echo "skipped loopherd's herdr plugin $version (no terminal); ${LOOPHERD_EXTRAS_NO_TERMINAL:-add --with-herdr-plugin to update it}"
    else
      herdr_plugin_skip
    fi
    return 0
  fi
  local verb=install question="Install loopherd's herdr plugin ($herdr_plugin_source)?"
  local run=(herdr plugin install "$herdr_plugin_source")
  if [[ -n "$version" && -n "$at_ref" ]]; then
    # update refetches the ref herdr installed from, never the new tag; an
    # install over a GitHub plugin replaces it, and a failed one leaves it.
    verb=reinstall question="Reinstall loopherd's herdr plugin at $release (installed $version, $from $ours)?"
    run+=(--ref "$release")
  elif [[ -n "$version" ]]; then
    # herdr updates from the ref it installed, which may not be this checkout's version.
    verb=update question="Update loopherd's herdr plugin (installed $version, $from $ours)?"
    run=(herdr plugin update loopherd)
  elif [[ -n "$at_ref" ]]; then
    run+=(--ref "$release")
  elif [[ -n "$release" ]]; then
    local herdr_says
    herdr_says=$(herdr --version </dev/null 2>/dev/null) || herdr_says=
    herdr_says=${herdr_says%%$'\n'*} # not head: see herdr_below_minimum
    echo "${herdr_says:-this herdr} can't install a plugin at a ref, so loopherd's herdr plugin comes from GitHub's default branch, not $release"
  fi
  if [[ "$want" == ask ]]; then
    read -r -p "$question [Y/n] " answer || answer=n # Ctrl-D is no
    [[ "$answer" != [nN]* ]] || {
      echo "skipped loopherd's herdr plugin"
      [[ -n "${herdr_plugin_installed:-}" ]] || record_extra herdr-plugin no
      return 0
    }
  else
    # Asked nothing, so herdr mustn't stop to confirm its own preview either.
    run+=(--yes)
  fi
  local timed=
  # Unless Ctrl-C can reach herdr, a hung clone or wedged server mustn't hang the
  # install; when it can, timeout(1) would swallow it, even with stdin redirected.
  if ! herdr_plugin_in_foreground && command -v timeout >/dev/null; then
    timed=1
    run=(timeout "$herdr_plugin_timeout" "${run[@]}")
  fi
  local status=0
  # Only the asked run lets herdr confirm its preview on the terminal.
  if [[ "$want" == ask ]]; then
    "${run[@]}" || status=$?
  else
    "${run[@]}" </dev/null || status=$?
  fi
  ((status == 0)) || [[ -n "${herdr_plugin_installed:-}" ]] || record_extra herdr-plugin failed
  if [[ -n "$timed" ]] && ((status == 124)); then
    echo "install: herdr plugin $verb timed out after ${herdr_plugin_timeout}s; the rest of the install is unaffected" >&2
  elif ((status != 0)); then
    echo "install: herdr plugin $verb failed; the rest of the install is unaffected" >&2
  else
    case $verb in
      # herdr exits 0 when its own install preview is declined, so only a listing proves it.
      install)
        if [[ -n "$(list_herdr_plugin)" ]]; then
          herdr_plugin_installed=1
          record_extra herdr-plugin yes
        else
          record_extra herdr-plugin no
        fi
        ;;
      update) say_updated_herdr_plugin "$version" "$ours" "$from" ;;
      reinstall) say_reinstalled_herdr_plugin "$version" "$release" ;;
    esac
    return 0
  fi
  [[ "$verb" != reinstall ]] ||
    echo "install: loopherd's herdr plugin is left at $version; to move it to $release: herdr plugin install $herdr_plugin_source --ref $release" >&2
}

# Usage: say_reinstalled_herdr_plugin <the version before> <the release tag>
say_reinstalled_herdr_plugin() {
  local listed now before=$1 release=$2
  listed=$(list_herdr_plugin) || return 0
  IFS=$'\x1f' read -r now _ <<<"$listed"
  # herdr exits 0 when its own install preview is declined.
  if [[ "$now" == "$before" ]]; then
    echo "loopherd's herdr plugin is still $before; to move it to $release: herdr plugin install $herdr_plugin_source --ref $release"
  elif [[ -n "$now" ]]; then
    echo "loopherd's herdr plugin is now $now"
  fi
}

# Usage: say_updated_herdr_plugin <the version before the update> <ours> <whose ours is>
say_updated_herdr_plugin() {
  local listed now before=$1 ours=$2 from=$3 why="herdr updates from the ref it installed"
  listed=$(list_herdr_plugin) || return 0
  IFS=$'\x1f' read -r now _ <<<"$listed"
  # A release's tag is on GitHub; a checkout may be a branch or unpushed.
  [[ -n "${LOOPHERD_EXTRAS_RELEASE:-}" ]] ||
    why="$why, or GitHub main doesn't have $ours yet (a branch, or an unpushed main), which no reinstall fixes until it's on main"
  if [[ "$now" == "$before" ]]; then
    echo "loopherd's herdr plugin is still $before after the update, not $from's $ours: $why. For a pinned ref, reinstall it by hand: $herdr_plugin_reinstall"
  elif [[ -n "$now" ]]; then
    echo "loopherd's herdr plugin is now $now"
  fi
}

# True when this shell is in its controlling terminal's foreground process group,
# so the terminal's Ctrl-C reaches it; false with no terminal, or backgrounded.
herdr_plugin_in_foreground() {
  local pgid tpgid
  (: </dev/tty) 2>/dev/null || return 1
  # A script's `&` without job control stays in the foreground group, but
  # starts the job with SIGINT ignored, which bash reports as this trap.
  [[ "$(trap -p INT)" != "trap -- '' SIGINT" ]] || return 1
  read -r pgid tpgid < <(ps -o pgid= -o tpgid= -p $$ 2>/dev/null) || return 0
  [[ -z "$tpgid" || "$pgid" == "$tpgid" ]]
}

# True when herdr is 0.9.4 or later, the first with `herdr plugin update`.
herdr_has_plugin_update() {
  local have
  have=$(herdr --version </dev/null 2>/dev/null | sed -n 's/^herdr \([0-9][0-9.]*\).*/\1/p' | head -n 1)
  [[ -n "$have" && "$(printf '%s\n' 0.9.4 "$have" | sort -V | head -n 1)" == 0.9.4 ]]
}

# Usage: herdr_plugin_skip [<why>]
herdr_plugin_skip() {
  if [[ -n "$herdr_plugin_no_terminal" ]]; then
    echo "skipped loopherd's herdr plugin (no terminal); ${LOOPHERD_EXTRAS_NO_TERMINAL:-add --with-herdr-plugin to install it}"
  else
    echo "skipped loopherd's herdr plugin: $1"
  fi
}

# Prints loopherd's version, source kind, root and GitHub owner/repo[/subdir],
# joined by \x1f, or nothing when herdr lists no loopherd plugin; fails when
# herdr can't list.
list_herdr_plugin() {
  # A wedged herdr server mustn't hang the install.
  run_read_only herdr plugin list --plugin loopherd --json |
    jq -er 'first(.result.plugins[] | select(.plugin_id == "loopherd") |
      [.version // "", .source.kind // "", .plugin_root // "",
        ([.source.owner, .source.repo, .source.subdir] | map(select(. != null and . != "")) | join("/"))]
      | join("\u001f")) // ""' 2>/dev/null
}
