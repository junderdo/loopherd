# Sourced by scripts/install-extras and scripts/install: how the installer's
# sections, questions and results look, as src/look.rs has them for
# loopherd setup and the summary (docs/decisions/D517.md).
#
# Text comes as arguments broken at spaces to fit 80 columns. One that starts
# with = is a path or command, printed whole without the =.

look_width=80
# 1 while the offers ask on a terminal: then they print sections, and a result
# is an indented line with a mark. Otherwise each is a plain line.
look_sections=

look_read_terminal() {
  look_lines= look_colour=
  local locale=${LC_ALL:-${LC_CTYPE:-${LANG:-}}}
  [[ -t 1 && "${TERM:-}" != dumb ]] || return 0
  [[ -n "${NO_COLOR:-}" || -z "${TERM:-}" ]] || look_colour=1
  case "$locale" in
    *[Uu][Tt][Ff]8* | *[Uu][Tt][Ff]-8*) look_lines=1 ;;
    # Windows names its code page elsewhere, and its console takes UTF-8.
    "") case "$(uname -s)" in MINGW* | MSYS* | CYGWIN*) look_lines=1 ;; esac ;;
  esac
}
look_read_terminal

# Turns sections on. read prints its prompt to stderr, so with stdout piped
# all goes there, to keep each question above its prompt.
look_start_sections() {
  look_sections=1
  [[ -t 1 || ! -t 2 ]] || exec >&2
  look_read_terminal
}

# Usage: look_paint <SGR code> <text>
look_paint() {
  if [[ -n "$look_colour" ]]; then printf '\033[%sm%s\033[0m' "$1" "$2"; else printf '%s' "$2"; fi
}

# Usage: look_wrap <columns before the first line> <indent of the rest> <text>...
# The caller has printed what stands before the first line.
look_wrap() {
  local at=$1 indent=$2 text word words started=
  shift 2
  for text in "$@"; do
    words=("${text#=}")
    [[ "$text" == =* ]] || read -r -a words <<<"$text"
    for word in ${words[@]+"${words[@]}"}; do
      if [[ -z "$started" ]]; then
        started=1
      elif ((at + 1 + ${#word} > look_width)); then
        printf '\n%s' "$indent"
        at=${#indent}
      else
        printf ' '
        at=$((at + 1))
      fi
      printf '%s' "$word"
      at=$((at + ${#word}))
    done
  done
  printf '\n'
}

# Usage: look_section <number> <title>
look_section() {
  [[ -n "$look_sections" ]] || return 0
  local line
  if [[ -n "$look_lines" ]]; then
    line="── $1 of 4 · $2 "
    while ((${#line} < 53)); do line+=─; done
  else
    line="---- $1 of 4: $2 ----"
  fi
  printf '\n%s\n' "$(look_paint 1 "$line")"
}

# Usage: look_question <title> <recommended|optional> <line>...
# What a question is about; each line is text, wrapped, or =a path or command.
look_question() {
  printf '\n  %s (%s)\n' "$(look_paint 1 "$1")" "$2"
  shift 2
  local line
  for line in "$@"; do
    printf '  '
    look_wrap 2 "  " "$line"
  done
}

# Usage: look_note <text>...
# More about a question than what it does, such as a list of what it touches.
look_note() {
  local indent=
  [[ -z "$look_sections" ]] || indent="  "
  printf '%s' "$indent"
  look_wrap "${#indent}" "$indent" "$@"
}

# Usage: look_ask <question with its options> <the answer Ctrl-D gives>
# Sets answer.
look_ask() {
  printf '\n'
  read -r -p "  $1 " answer || { answer=$2; printf '\n'; }
}

# Usage: look_result <done|skipped|failed> <text>...
look_result() {
  local mark=$1 colour
  shift
  if [[ -z "$look_sections" ]]; then
    look_wrap 0 "  " "$@"
    return
  fi
  case "$mark$look_lines" in
    done1) mark=✓ colour=32 ;; done) mark=+ colour=32 ;;
    failed1) mark=✗ colour=31 ;; failed) mark=x colour=31 ;;
    *) mark=- colour=2 ;;
  esac
  printf '  %s ' "$(look_paint "$colour" "$mark")"
  look_wrap 4 "    " "$@"
}

# Usage: look_say <done|skipped|failed> <text>...
# A result no question came before, so set off by a blank line.
look_say() {
  [[ -z "$look_sections" ]] || printf '\n'
  look_result "$@"
}

# Usage: look_detail <text>...
# What a step did, above its result.
look_detail() {
  local indent=
  [[ -z "$look_sections" ]] || indent="    "
  printf '%s' "$indent"
  look_wrap "${#indent}" "$indent  " "$@"
}

# Usage: look_run <command>...
# Runs it, its output as details, and returns its status.
look_run() {
  local line
  [[ -n "$look_sections" ]] || { "$@"; return; }
  (set -o pipefail; "$@" | while IFS= read -r line; do look_detail "$line"; done)
}

# Usage: look_install <text>...
# One of scripts/install's own messages.
look_install() {
  look_wrap 0 "  " install: "$@"
}
