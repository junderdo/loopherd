# Sourced by scripts/install-extras after install-herdr-plugin.bash: offers herdr
# key bindings for the plugin's actions (docs/decisions/D129.md).

# Usage: offer_herdr_keys <ask|yes|no> <installed loopherd> <--settings file, or empty>
# Never fails: the bindings are optional, so a failure is only reported.
offer_herdr_keys() {
  local want=$1 loopherd=$2 settings=$3 answer listed
  [[ "$want" != no ]] || return 0
  # The plugin's offer, asked first, said why for both.
  [[ -z "$look_sections" || -z "${herdr_offers_stopped:-}" ]] || return 0
  if [[ -n "$settings" ]]; then
    look_say skipped "skipped herdr key bindings: a --settings run never writes herdr's config"
    return 0
  fi
  if [[ "$want" == ask && ! -t 0 ]]; then
    look_say skipped "skipped herdr key bindings (no terminal); ${LOOPHERD_EXTRAS_NO_TERMINAL:-add --with-herdr-keys to add them}"
    return 0
  fi
  if ! command -v herdr >/dev/null; then
    look_say skipped "skipped herdr key bindings: no herdr on PATH"
    return 0
  fi
  if [[ -z "${herdr_plugin_installed:-}" ]]; then
    if ! listed=$(list_herdr_plugin); then
      look_say skipped "skipped herdr key bindings: herdr couldn't list its plugins" "=(herdr plugin list --plugin loopherd)"
      return 0
    fi
    if [[ -z "$listed" ]]; then
      look_say skipped "skipped herdr key bindings: loopherd's herdr plugin isn't installed"
      return 0
    fi
  fi
  if [[ "$want" == ask ]]; then
    look_question "Key bindings" optional \
      "prefix+m opens the herd view, prefix+shift+m the view beside the shepherd." \
      "Off by default: it adds them to herdr's config.toml, apart from any key or action already bound."
    look_ask "Add them? [y/N]" ""
    [[ "$answer" == [yY]* ]] || { look_result skipped skipped; record_extra herdr-keys no; return 0; }
  fi
  if look_run "$loopherd" install-herdr-keys; then
    record_extra herdr-keys yes
    [[ "$want" != ask ]] || look_result done added
  else
    record_extra herdr-keys failed
    herdr_failed "herdr key bindings failed; the rest of the install is unaffected"
  fi
}
