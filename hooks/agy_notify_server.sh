#!/bin/bash
# Hook script that posts Antigravity CLI (agy) SessionStart/PreInvocation/Stop
# events to Session Manager. Always prints valid JSON to stdout and exits 0.

HOOK_BASE_URL="${SM_HOOK_BASE_URL:-http://localhost:8420}"
HOOK_URL="${SM_AGY_HOOK_URL:-${HOOK_BASE_URL%/}/hooks/agy}"
HOOK_LOG_PATH="${AGY_HOOK_LOG_PATH:-/tmp/agy-hooks.log}"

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
HOOK_EVENT=$(printf '%s' "$INPUT" | jq -r '.hookEventName // empty' 2>/dev/null || true)

if [ "$HOOK_EVENT" = "Stop" ] && { [ -n "${SM_HOOK_BASE_URL:-}" ] || [ -n "${SM_AGY_HOOK_URL:-}" ]; }; then
  TRANSCRIPT_PATH=$(printf '%s' "$INPUT" | jq -r '.transcriptPath // empty' 2>/dev/null || true)
  if [ -n "$TRANSCRIPT_PATH" ] && [ -f "$TRANSCRIPT_PATH" ]; then
    LAST_MSG=$(tail -n 200 "$TRANSCRIPT_PATH" | jq -rs '
      reverse
      | map(select(.type == "PLANNER_RESPONSE" and (.content // "" | type == "string") and ((.content // "") | gsub("^\\s+|\\s+$"; "") != "")))
      | .[0].content // empty
    ' 2>/dev/null || true)
    if [ -n "$LAST_MSG" ]; then
      INPUT=$(printf '%s' "$INPUT" | jq -c --arg msg "$LAST_MSG" '. + {sm_last_message: $msg}' 2>/dev/null || printf '%s' "$INPUT")
    fi
  fi
fi

PAYLOAD=$(printf '%s' "$INPUT" | jq -c \
  --arg sid "$CLAUDE_SESSION_MANAGER_ID" \
  --arg emitted "$EMITTED_AT" \
  '. + {session_manager_id: $sid} + (if $emitted != "" then {sm_hook_emitted_at: $emitted} else {} end)' 2>/dev/null) || {
  printf '{}\n'
  exit 0
}

CURL_HEADERS=(-H "Content-Type: application/json")
if [ -n "${SM_HOOK_SECRET:-}" ]; then
  CURL_HEADERS+=(-H "X-SM-Hook-Secret: $SM_HOOK_SECRET")
fi

# SessionStart runs once per conversation and can return an optional handoff doc
# to re-inject via injectSteps; wait briefly synchronously.
if [ "$HOOK_EVENT" = "SessionStart" ]; then
  RESPONSE=$(curl -s --max-time 2 --connect-timeout 1 -X POST "$HOOK_URL" \
    "${CURL_HEADERS[@]}" -d "$PAYLOAD" 2>/dev/null || true)
  HANDOFF_PATH=$(printf '%s' "$RESPONSE" | jq -r '.inject_handoff_path // empty' 2>/dev/null || true)
  if [ -n "$HANDOFF_PATH" ] && [ -f "$HANDOFF_PATH" ]; then
    jq -c -n --rawfile ctx "$HANDOFF_PATH" '{
      injectSteps: [{systemMessage: {systemMessage: $ctx}}]
    }' 2>/dev/null || printf '{}\n'
    exit 0
  fi
  printf '{}\n'
  exit 0
fi

# PreInvocation and Stop detach so agy never blocks on HTTP delivery.
(
  echo "$(date): Agy hook ($HOOK_EVENT)" >> "$HOOK_LOG_PATH"
  RESPONSE=$(curl -s --max-time 5 --connect-timeout 2 -X POST "$HOOK_URL" \
    "${CURL_HEADERS[@]}" -d "$PAYLOAD" 2>&1)
  echo "$RESPONSE" >> "$HOOK_LOG_PATH"
) </dev/null >/dev/null 2>&1 &
disown 2>/dev/null || true

printf '{}\n'
exit 0
