# Sourced by scripts/install-extras: offers the mattpocock-skills plugin, leaving the
# human's own skills as they are (docs/decisions/D26.md).

skills_plugin=mattpocock-skills
skills_marketplace=claude-plugins-official
skills_marketplace_repo=anthropics/claude-plugins-official
skills_id="$skills_plugin@$skills_marketplace"

skills_marketplace_dir() {
  run_read_only claude plugin marketplace list --json |
    jq -r --arg m "$skills_marketplace" '.[] | select(.name == $m) | .installLocation' 2>/dev/null
}

# Prints the plugin's skill names from its manifest: in the repo and at the
# commit the added marketplace's catalog names, else at mattpocock/skills HEAD.
# Fails when it can't read them.
skills_plugin_names() {
  local catalog repo=mattpocock/skills ref=HEAD source
  catalog="$(skills_marketplace_dir)/.claude-plugin/marketplace.json"
  if [[ -r "$catalog" ]]; then
    source=$(jq -r --arg p "$skills_plugin" '
      first(.plugins[] | select(.name == $p) | .source) |
      ((.repo // (.url // "" | capture("github\\.com[/:](?<r>[^/]+/[^/]+?)(\\.git)?/*$").r)) + " " + (.sha // "HEAD"))
    ' "$catalog" 2>/dev/null) || return 1
    read -r repo ref <<<"$source"
    [[ -n "$repo" && -n "$ref" ]] || return 1
  fi
  command -v curl >/dev/null || return 1
  # A manifest's skills is a path or a list of them; without one Claude scans
  # skills/, which a single fetch can't list, so that counts as unreadable.
  curl -fsSL --max-time 10 "https://raw.githubusercontent.com/$repo/$ref/.claude-plugin/plugin.json" 2>/dev/null |
    jq -er '
      .skills | if type == "string" then [.] elif type == "array" then . else error("no skills") end |
      .[] | sub("/+$"; "") | split("/") | last | select(. != "" and . != "." and . != "..")
    ' 2>/dev/null
}

skills_list_overlaps() {
  local skills_dir=$1 names name overlaps=()
  if ! names=$(skills_plugin_names); then
    look_note "could not read the $skills_plugin plugin's skill names, so overlaps with" "=$skills_dir" "are not listed"
    return 0
  fi
  while IFS= read -r name; do
    if [[ -n "$name" && (-e "$skills_dir/$name" || -L "$skills_dir/$name") ]]; then
      overlaps+=("  $skills_dir/$name")
    fi
  done <<<"$names"
  ((${#overlaps[@]})) || return 0
  look_note "the $skills_plugin plugin has skills named like these of yours; both will load, the plugin's as $skills_plugin:<name>:"
  for name in "${overlaps[@]}"; do look_note "=$name"; done
}

skills_installed() {
  command -v claude >/dev/null && run_read_only claude plugin list --json | jq -e --arg id "$skills_id" \
    'any(.[]; .id == $id and (.scope == "user" or .scope == "managed"))' >/dev/null 2>&1
}

# Usage: skills_failed <text>...
skills_failed() {
  look_result failed "$([[ -n "$look_sections" ]] && echo failed: || echo install:)" "$@" >&2
}

# Usage: offer_skills <ask|yes|no|update> <claude config dir> [--name-dir]
# --name-dir names the config dir in what it prints, for a dir that isn't the human's default.
# update installs nothing: Claude updates its own plugins, so it only prints how.
offer_skills() {
  local want=$1 skills_dir=$2/skills answer where= env= overlaps
  [[ "${3:-}" != --name-dir ]] || where="in $2" env="CLAUDE_CONFIG_DIR=$2 "
  [[ "$want" != no ]] || return 0
  if [[ "$want" == update ]]; then
    skills_installed || return 0
    look_say done "the $skills_plugin plugin" ${where:+"=$where"} "updates through Claude:" "=${env}claude plugin update $skills_id"
    return 0
  fi
  if skills_installed; then
    look_say done "the $skills_plugin plugin is already" "=installed${where:+ $where};" "left as is"
    record_extra skills yes
    return 0
  fi
  if [[ "$want" == ask && ! -t 0 ]]; then
    look_say skipped "skipped the $skills_plugin plugin (no terminal); ${LOOPHERD_EXTRAS_NO_TERMINAL:-add --with-skills to install it}"
    return 0
  fi
  if ! command -v claude >/dev/null; then
    look_say skipped "skipped the $skills_plugin plugin: no claude CLI on PATH"
    return 0
  fi
  [[ "$want" != ask ]] || look_question "Skills plugin" recommended \
    "loopherd's herd templates use these skills." \
    "Adds the $skills_plugin plugin to Claude Code${where:+ $where}."
  overlaps=$(skills_list_overlaps "$skills_dir")
  [[ -z "$overlaps" ]] || printf '%s%s\n' "${look_sections:+$'\n'}" "$overlaps"
  if [[ "$want" == ask ]]; then
    look_ask "Install it? [Y/n]" n # Ctrl-D is no
    [[ "$answer" != [nN]* ]] || { look_result skipped skipped; record_extra skills no; return 0; }
  fi
  # Bun on macOS fails on a terminal stdin (kqueue EINVAL). Neither call asks: the plugin's marketplace entry
  # is not a command source and has no headersHelper. With stdin from /dev/null, either is refused with exit 1.
  if [[ -z "$(skills_marketplace_dir)" ]]; then
    claude plugin marketplace add "$skills_marketplace_repo" </dev/null || {
      skills_failed "could not add the $skills_marketplace_repo marketplace"
      return 1
    }
  fi
  claude plugin install "$skills_id" </dev/null || {
    skills_failed "=claude plugin install $skills_id" failed
    return 1
  }
  if [[ -n "$look_sections" ]]; then
    look_result done installed
  else
    look_result done "installed the $skills_plugin plugin" ${where:+"=$where"}
  fi
  record_extra skills yes
}
