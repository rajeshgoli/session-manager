#!/bin/bash
# Antigravity CLI (agy) per-session statusLine command for sm context monitor.
# Injected via `agy --settings <file>`, so global ~/.gemini/antigravity-cli/settings.json
# is never mutated. Delegates visual rendering to any user-configured statusLine command.

set -u

HOOK_BASE_URL="${SM_HOOK_BASE_URL:-http://localhost:8420}"
HOOK_URL="${SM_CONTEXT_HOOK_URL:-${HOOK_BASE_URL%/}/hooks/context-usage}"
USER_SETTINGS="${HOME}/.gemini/antigravity-cli/settings.json"

INPUT=$(cat)

post_usage() {
  [ -z "${SM_STATUSLINE_ACTIVE:-}" ] || return 0
  [ -n "${CLAUDE_SESSION_MANAGER_ID:-}" ] || return 0
  [ -n "$INPUT" ] || return 0
  command -v jq >/dev/null 2>&1 || return 0

  local body
  body=$(
    printf '%s' "$INPUT" | jq -c \
      --arg sid "$CLAUDE_SESSION_MANAGER_ID" \
      'def stamp:
         now as $t | ($t | floor) as $s
         | ($s | strftime("%Y-%m-%dT%H:%M:%S"))
           + "." + (("000000" + ((($t - $s) * 1000000) | floor | tostring))[-6:])
           + "Z";
       select(.context_window.used_percentage != null)
       | {session_id: $sid,
          provider: "agy",
          used_percentage: .context_window.used_percentage,
          total_input_tokens: (.context_window.total_input_tokens // 0),
          context_window_tokens: (.context_window.context_window_size // null),
          model_id: (.model.id // null),
          sm_hook_emitted_at: stamp}' 2>/dev/null
  ) || return 0
  [ -n "$body" ] || return 0

  local headers=(-H "Content-Type: application/json")
  if [ -n "${SM_HOOK_SECRET:-}" ]; then
    headers+=(-H "X-SM-Hook-Secret: $SM_HOOK_SECRET")
  fi

  (
    curl -s --max-time 2 --connect-timeout 1 -X POST "$HOOK_URL" \
      "${headers[@]}" -d "$body" >/dev/null 2>&1
  ) </dev/null >/dev/null 2>&1 &
  disown 2>/dev/null || true
}

render() {
  local delegate=""
  if [ -z "${SM_STATUSLINE_ACTIVE:-}" ] && [ -r "$USER_SETTINGS" ] && command -v jq >/dev/null 2>&1; then
    local candidate
    candidate=$(jq -r 'if (.statusLine.type // "") == "command" and (.statusLine.enabled // true) then (.statusLine.command // empty) else empty end' "$USER_SETTINGS" 2>/dev/null || true)
    case "$candidate" in
      *agy_context_monitor.sh*) delegate="" ;;
      *) delegate="$candidate" ;;
    esac
  fi

  if [ -n "$delegate" ]; then
    printf '%s' "$INPUT" | SM_STATUSLINE_ACTIVE=1 sh -c "$delegate" 2>/dev/null
    return 0
  fi

  if command -v jq >/dev/null 2>&1; then
    printf '%s' "$INPUT" | jq -r '
      (.model.display_name // .model.id // "") as $m
      | (.context_window.used_percentage
          | if type == "number" then (((. * 10 | round) / 10) | tostring) else "" end) as $p
      | if $m != "" and $p != "" then "\($m) · \($p)% ctx"
        elif $p != "" then "\($p)% ctx"
        else $m end
    ' 2>/dev/null
  fi
  return 0
}

post_usage
render
exit 0
