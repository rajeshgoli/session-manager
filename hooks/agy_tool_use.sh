#!/bin/bash
# Log Antigravity CLI (agy) PostToolUse events to Session Manager.
# Always emits {} to stdout and exits 0.

FALLBACK_DIR="${HOME}/.local/share/claude-sessions"
FALLBACK_FILE="${FALLBACK_DIR}/tool_usage_fallback.jsonl"
HOOK_BASE_URL="${SM_HOOK_BASE_URL:-http://localhost:8420}"
HOOK_URL="${SM_TOOL_USE_HOOK_URL:-${HOOK_BASE_URL%/}/hooks/tool-use}"

hook_emitted_at() {
  local stamp
  stamp=$(date -u +%Y-%m-%dT%H:%M:%S.%N 2>/dev/null || true)
  case "$stamp" in
    *%N*|'')
      stamp=$(perl -MTime::HiRes=time -e '
        my $t = time;
        my @g = gmtime(int($t));
        printf("%04d-%02d-%02dT%02d:%02d:%02d.%06dZ",
          $g[5]+1900, $g[4]+1, $g[3], $g[2], $g[1], $g[0], ($t-int($t))*1000000);
      ' 2>/dev/null || true)
      ;;
    *)
      stamp="${stamp}Z"
      ;;
  esac
  if [ -z "$stamp" ]; then
    stamp=$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || true)
  fi
  printf '%s' "$stamp"
}

INPUT=$(cat)

if [ -z "${CLAUDE_SESSION_MANAGER_ID:-}" ] || [ -z "$INPUT" ] || ! command -v jq >/dev/null 2>&1; then
  printf '{}\n'
  exit 0
fi

EMITTED_AT="$(hook_emitted_at)"

PAYLOAD=$(printf '%s' "$INPUT" | jq -c \
  --arg sid "$CLAUDE_SESSION_MANAGER_ID" \
  --arg emitted "$EMITTED_AT" '{
  session_manager_id: $sid,
  provider: "agy",
  hook_event_name: (.hookEventName // "PostToolUse"),
  session_id: (.conversationId // null),
  parent_conversation_id: (.parentConversationId // null),
  tool_name: (.toolCall.name // "unknown"),
  tool_input: (.toolCall.args // null),
  tool_use_id: (.toolCall.id // null),
  tool_response: (if (.error // "") != "" then {error: .error} else null end),
  cwd: (.cwd // null)
} + (if $emitted != "" then {sm_hook_emitted_at: $emitted} else {} end)' 2>/dev/null) || {
  printf '{}\n'
  exit 0
}

(
  CURL_HEADERS=(-H "Content-Type: application/json")
  if [ -n "${SM_HOOK_SECRET:-}" ]; then
    CURL_HEADERS+=(-H "X-SM-Hook-Secret: $SM_HOOK_SECRET")
  fi
  if ! curl -s --max-time 1 --connect-timeout 0.5 -X POST "$HOOK_URL" \
      "${CURL_HEADERS[@]}" -d "$PAYLOAD" >/dev/null 2>&1; then
    mkdir -p "$FALLBACK_DIR"
    printf '%s\n' "$PAYLOAD" >> "$FALLBACK_FILE"
  fi
) </dev/null >/dev/null 2>&1 &
disown 2>/dev/null || true

printf '{}\n'
exit 0
