#!/bin/bash
# SessionStart(source=compact) hook for the sm context monitor (sm#249).
#
# Runs once the compacted session is back up. Two jobs, both answered by a single
# request:
#   1. Acknowledge the compaction to the server, closing the cycle opened by
#      precompact_notify.sh.
#   2. Re-inject the session's last handoff doc as additional context, so the
#      work that was written down precisely because compaction was coming is
#      what the agent wakes up holding (sm#196).
#
# The handoff path comes back on the acknowledgement's own response rather than
# from a follow-up read of /sessions/{id}. That route is an ordinary API
# endpoint behind Google auth, which a hook on a remote node cannot satisfy — it
# carries a node hook secret and nothing else, and only /hooks/* accepts that.
#
# Only the reinjection JSON may reach stdout: Claude parses this hook's stdout.

set -u

HOOK_BASE_URL="${SM_HOOK_BASE_URL:-http://localhost:8420}"
HOOK_URL="${SM_CONTEXT_HOOK_URL:-${HOOK_BASE_URL%/}/hooks/context-usage}"

cat >/dev/null 2>&1

if [ -z "${CLAUDE_SESSION_MANAGER_ID:-}" ] || ! command -v jq >/dev/null 2>&1; then
  exit 0
fi

# A `claude -p` or Agent SDK run (CLAUDE_CODE_ENTRYPOINT=sdk-*) started from a
# seat's shell inherits CLAUDE_SESSION_MANAGER_ID, but it is a separate
# conversation, not the seat's. Reporting it would act on the seat's context
# state (sm#2804). sm launches every Claude seat interactively (`cli`).
case "${CLAUDE_CODE_ENTRYPOINT:-}" in
  sdk-*) exit 0 ;;
esac

HEADERS=(-H "Content-Type: application/json")
if [ -n "${SM_HOOK_SECRET:-}" ]; then
  HEADERS+=(-H "X-SM-Hook-Secret: $SM_HOOK_SECRET")
fi

BODY=$(jq -c -n --arg sid "$CLAUDE_SESSION_MANAGER_ID" \
  '{session_id: $sid, event: "compaction_complete"}' 2>/dev/null) || exit 0

RESPONSE=$(curl -s --max-time 3 --connect-timeout 2 -X POST "$HOOK_URL" \
  "${HEADERS[@]}" -d "$BODY" 2>/dev/null) || exit 0

HANDOFF_PATH=$(printf '%s' "$RESPONSE" | jq -r '.last_handoff_path // empty' 2>/dev/null) || exit 0

if [ -n "$HANDOFF_PATH" ] && [ -f "$HANDOFF_PATH" ]; then
  jq -n --rawfile ctx "$HANDOFF_PATH" '{
    hookSpecificOutput: {
      hookEventName: "SessionStart",
      additionalContext: $ctx
    }
  }' 2>/dev/null
fi

exit 0
