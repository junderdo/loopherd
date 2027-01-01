# Sourced by scripts/install-extras: offers loopherd's agent types without ever
# overwriting a file the human owns or edited unasked (docs/decisions/D26.md).
#
# The ledger holds "<sha256> <path>" for each file loopherd installed, so a
# file whose hash still matches is loopherd's to update.

agent_names=(builder reviewer researcher scout)

agents_sha() {
  if command -v sha256sum >/dev/null; then sha256sum <"$1"; else shasum -a 256 <"$1"; fi | cut -d' ' -f1
}

agents_recorded() {
  [[ -r "$agents_ledger" ]] || return 0
  LEDGER_PATH="$1" awk '{ h = $1; sub(/^[^ ]+ /, ""); if ($0 == ENVIRON["LEDGER_PATH"]) r = h } END { print r }' "$agents_ledger"
}

# offer_agents runs where set -e is off, its failure being caught, so each step
# that writes returns its own failure.
agents_record() {
  local path=$1 sha=$2 tmp
  mkdir -p "$(dirname "$agents_ledger")" || return 1
  tmp=$(mktemp "$agents_ledger.XXXXXX") || return 1
  {
    { [[ ! -r "$agents_ledger" ]] ||
      LEDGER_PATH="$path" awk '{ line = $0; sub(/^[^ ]+ /, ""); if ($0 != ENVIRON["LEDGER_PATH"]) print line }' "$agents_ledger" >"$tmp"; } &&
      printf '%s %s\n' "$sha" "$path" >>"$tmp" &&
      mv -f "$tmp" "$agents_ledger"
  } || { rm -f "$tmp"; return 1; }
}

# Copies by rename, so a symlink at $2 is replaced rather than written through.
agents_copy() {
  local want=$1 target=$2 tmp
  mkdir -p "$(dirname "$target")" || return 1
  tmp=$(mktemp "$(dirname "$target")/.loopherd-agent.XXXXXX") || return 1
  { cp "$want" "$tmp" && chmod 644 "$tmp" && mv -f "$tmp" "$target"; } || { rm -f "$tmp"; return 1; }
  agents_record "$target" "$(agents_sha "$want")"
}

# Prints each other file under the agents dir whose frontmatter declares
# name: $1, since Claude knows an agent by that name, not by its filename.
agents_declaring() {
  [[ -d "$agents_dir" ]] || return 0
  local file
  while IFS= read -r -d '' file; do
    [[ "$file" != "$2" ]] || continue
    awk -v n="$1" '
      NR == 1 && $0 != "---" { exit }
      NR > 1 && $0 == "---" { exit }
      NR > 1 && sub(/^name:[ \t]*/, "") { sub(/[ \t]+$/, ""); gsub(/^["'\'']|["'\'']$/, ""); found = ($0 == n); exit }
      END { exit !found }' "$file" 2>/dev/null && echo "$file"
  done < <(find "$agents_dir" \( -type f -o -type l \) -name '*.md' -print0)
  return 0
}

# Sets conflict to why $2 needs a question, empty when it is absent, already
# loopherd's text, or unchanged since loopherd installed it. Sets
# conflict_elsewhere when the clash is another file, so overwriting $2 can't
# settle it, with conflict_short naming only the first of several, and conflict_ours when $2 is then still as loopherd installed it. Anything it can't read or hash counts as the human's.
agents_check() {
  local want=$1 target=$2 agent=$3 sha recorded others
  conflict= conflict_elsewhere= conflict_ours= conflict_short=
  others=$(agents_declaring "$agent" "$target")
  if [[ -n "$others" ]]; then
    conflict="${others//$'\n'/, } already declares name: $agent" conflict_elsewhere=1
    conflict_short=$conflict
    if [[ "$others" == *$'\n'* ]]; then
      conflict_short="${others%%$'\n'*} and $(($(wc -l <<<"$others") - 1)) more already declare name: $agent"
    fi
    if [[ -f "$target" && -r "$target" && ! -L "$target" ]]; then
      sha=$(agents_sha "$target")
      [[ "$sha" != "$(agents_recorded "$target")" ]] || conflict_ours=1
    fi
    return
  fi
  [[ -e "$target" || -L "$target" ]] || return 0
  if [[ ! -f "$target" || ! -r "$target" ]]; then
    conflict="yours and unreadable"
    return
  fi
  sha=$(agents_sha "$target")
  [[ -n "$sha" && "$sha" != "$(agents_sha "$want")" ]] || return 0
  if [[ -L "$target" ]]; then
    conflict="a symlink you own"
    return
  fi
  recorded=$(agents_recorded "$target")
  [[ -z "$recorded" || "$sha" != "$recorded" ]] || return 0
  if [[ -n "$recorded" ]]; then conflict="edited since loopherd installed it"; else conflict="yours, not loopherd's"; fi
}

# Loopherd's text for $1 installed as loopherd-$1, which Claude knows by that name.
agents_aliased() {
  sed "1,/^---\$/ s/^name: $1\$/name: loopherd-$1/" "$agents_src/$1.md" >"$agents_tmp/loopherd-$1.md" || return 1
  echo "$agents_tmp/loopherd-$1.md"
}

agents_place() {
  local name=$1 want=$2 target=$3 agent=$4 can_alias=$5 choice backup
  agents_check "$want" "$target" "$agent"
  if [[ -z "$conflict" ]]; then
    if [[ ! -e "$target" && ! -L "$target" ]]; then
      agents_copy "$want" "$target" || return 1
      look_detail installed "=$target"
    elif [[ "$(agents_sha "$target")" == "$(agents_sha "$want")" ]]; then
      [[ -L "$target" ]] || agents_record "$target" "$(agents_sha "$want")" || return 1
      look_detail "=$target" "already up to date"
    else
      agents_copy "$want" "$target" || return 1
      look_detail updated "=$target"
    fi
    return
  fi
  if [[ -n "$conflict_ours" ]]; then
    look_detail "left loopherd's" "=$target" "as is: $conflict"
    return
  fi
  if [[ ! -t 0 ]]; then
    look_detail kept "=$target" "($conflict); rerun the installer on a terminal to choose"
    agents_kept=1
    return
  fi
  local can_overwrite=
  [[ -n "$conflict_elsewhere" || ! -f "$target" || ! -r "$target" ]] || can_overwrite=1
  local options="[k]eep it" keys=K answer about=("=$target" "$conflict.")
  [[ -z "$can_overwrite" ]] || options+=", [o]verwrite it after a backup" keys+=/o
  [[ -z "$can_alias" ]] || options+=", or add [l]oopherd-$name.md" keys+=/l
  # Three lines at most, the options on one.
  [[ -z "$conflict_elsewhere" ]] || about=("$conflict_short.")
  look_question "Keep your $agent" recommended "${about[@]}" "$options."
  look_ask "Keep yours? [$keys]" ""
  choice=$answer
  local action=keep
  case "$choice" in
    o | O) [[ -z "$can_overwrite" ]] || action=overwrite ;;
    l | L) [[ -z "$can_alias" ]] || action=alias ;;
  esac
  case "$action" in
    overwrite)
      backup="$target.$(date -u +%Y%m%dT%H%M%SZ).bak"
      if ! cp -P "$target" "$backup"; then
        look_result failed kept "=$target:" "could not back it up to" "=$backup"
        agents_kept=1
        return
      fi
      agents_copy "$want" "$target" || return 1
      look_result done overwrote "=$target;" backup "=$backup"
      ;;
    alias)
      want=$(agents_aliased "$name") || return 1
      agents_place "$name" "$want" "$agents_dir/loopherd-$name.md" "loopherd-$name" ""
      ;;
    keep) look_result skipped kept "=$target"; agents_kept=1 ;;
  esac
}

# The ledger keys on paths, so every spelling of the dir must name it the same way.
agents_resolve_dir() {
  [[ ! -d "$agents_dir" ]] || agents_dir=$(cd "$agents_dir" && pwd -P)
}

# Sets pick_want, pick_target, pick_agent and pick_can_alias for agent $1. One installed
# as loopherd-<name> before stays there.
agents_pick() {
  local alias="$agents_dir/loopherd-$1.md"
  if [[ -e "$alias" && -n "$(agents_recorded "$alias")" ]]; then
    pick_want=$(agents_aliased "$1") || return 1
    pick_target=$alias pick_agent="loopherd-$1" pick_can_alias=
  else
    pick_want="$agents_src/$1.md" pick_target="$agents_dir/$1.md" pick_agent=$1 pick_can_alias=1
  fi
}

# Stops at the first that fails: the rest would fail the same way.
agents_place_all() {
  local name
  mkdir -p "$agents_dir" || return 1
  agents_resolve_dir
  agents_kept=
  for name in "${agent_names[@]}"; do
    agents_pick "$name" || return 1
    agents_place "$name" "$pick_want" "$pick_target" "$pick_agent" "$pick_can_alias" || return 1
  done
}

# Usage: offer_agents <ask|--with-agents|--no-extras|--update> <source dir> <agents dir> <ledger>
# --update refreshes only the agent types still in the agents dir that the ledger says loopherd installed.
offer_agents() {
  local extras=$1 name answer
  agents_src=$2 agents_dir=$3 agents_ledger=$4
  [[ "$extras" != --no-extras ]] || return 0
  agents_resolve_dir
  agents_tmp=$(mktemp -d) || return 1
  trap 'rm -rf "$agents_tmp"' EXIT
  if [[ "$extras" == --update ]]; then
    for name in "${agent_names[@]}"; do
      agents_pick "$name" || return 1
      [[ -z "$(agents_recorded "$pick_target")" || ! (-e "$pick_target" || -L "$pick_target") ]] ||
        agents_place "$name" "$pick_want" "$pick_target" "$pick_agent" "$pick_can_alias" || return 1
    done
    rm -rf "$agents_tmp"
    return 0
  fi
  local overlaps=() installed=1
  for name in "${agent_names[@]}"; do
    agents_pick "$name" || return 1
    agents_check "$pick_want" "$pick_target" "$pick_agent"
    [[ -z "$conflict" ]] || overlaps+=("  $pick_target: $conflict")
    [[ -z "$conflict" && -f "$pick_target" && "$(agents_sha "$pick_target")" == "$(agents_sha "$pick_want")" ]] || installed=
  done
  # Unasked, so the ledger is left alone: a copy the human made stays theirs.
  if [[ -n "$installed" && "$extras" == ask ]]; then
    look_say done "loopherd's agent types are already installed in" "=$agents_dir;" "left as is"
    record_extra agents yes
    rm -rf "$agents_tmp"
    return 0
  fi
  if [[ "$extras" == ask && ! -t 0 ]]; then
    look_say skipped "skipped loopherd's agent types (no terminal); ${LOOPHERD_EXTRAS_NO_TERMINAL:-add --with-agents to install them}"
    rm -rf "$agents_tmp"
    return 0
  fi
  [[ "$extras" != ask ]] || look_question "Agent types" optional \
    "Adds Claude subagents a herd can use: ${agent_names[*]}." \
    "Off by default: it adds files to your own Claude config, in" "=$agents_dir."
  if ((${#overlaps[@]})); then
    [[ -z "$look_sections" ]] || echo
    look_note "loopherd's agent types overlap these files in" "=$agents_dir:"
    for name in "${overlaps[@]}"; do look_note "=$name"; done
  fi
  if [[ "$extras" == ask ]]; then
    look_ask "Install them? [y/N]" ""
    [[ "$answer" == [yY]* ]] || { look_result skipped skipped; record_extra agents no; rm -rf "$agents_tmp"; return 0; }
  fi
  if ! agents_place_all; then
    record_extra agents failed
    [[ "$extras" != ask ]] || look_result failed failed
    return 1
  fi
  if [[ -n "$agents_kept" ]]; then
    record_extra agents partly
    [[ "$extras" != ask ]] || look_result done "installed, apart from the files you kept"
  else
    record_extra agents yes
    [[ "$extras" != ask ]] || look_result done installed
  fi
  rm -rf "$agents_tmp"
}
