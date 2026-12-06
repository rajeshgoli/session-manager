#!/bin/bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${SM_AGY_HOOKS_DIR:-$HOME/.local/share/claude-sessions/agy-hooks}"
HOOKS_JSON="${SM_AGY_HOOKS_JSON:-$HOME/.gemini/config/hooks.json}"

HOOK_SCRIPTS=(
  agy_notify_server.sh
  agy_tool_use.sh
  agy_context_monitor.sh
)

mkdir -p "$TARGET_DIR"
for hook in "${HOOK_SCRIPTS[@]}"; do
  cp "$REPO_ROOT/hooks/$hook" "$TARGET_DIR/$hook"
  chmod +x "$TARGET_DIR/$hook"
  echo "Installed $hook to $TARGET_DIR/$hook"
done

mkdir -p "$(dirname "$HOOKS_JSON")"
python3 - "$HOOKS_JSON" "$TARGET_DIR" <<'PY'
import json
import os
import sys

hooks_path, hooks_dir = sys.argv[1], sys.argv[2]

try:
    with open(hooks_path) as handle:
        data = json.load(handle)
except FileNotFoundError:
    data = {}
except json.JSONDecodeError:
    sys.exit(f"{hooks_path} is not valid JSON; register session-manager hooks manually")

if not isinstance(data, dict):
    sys.exit(f"{hooks_path} must be a JSON object")

notify = os.path.join(hooks_dir, "agy_notify_server.sh")
tool_use = os.path.join(hooks_dir, "agy_tool_use.sh")

entry = {
    "enabled": True,
    "SessionStart": [{"type": "command", "command": notify, "timeout": 5}],
    "PreInvocation": [{"type": "command", "command": notify, "timeout": 5}],
    "PostToolUse": [
        {
            "matcher": "*",
            "hooks": [{"type": "command", "command": tool_use, "timeout": 5}],
        }
    ],
    "Stop": [{"type": "command", "command": notify, "timeout": 5}],
}

if data.get("session-manager") == entry:
    print(f"Hooks already registered in {hooks_path}")
    sys.exit(0)

data["session-manager"] = entry
try:
    mode = os.stat(hooks_path).st_mode & 0o777
except FileNotFoundError:
    mode = 0o600

tmp_path = f"{hooks_path}.tmp"
with open(tmp_path, "w") as handle:
    json.dump(data, handle, indent=2)
    handle.write("\n")
os.chmod(tmp_path, mode)
os.replace(tmp_path, hooks_path)
print(f"Registered session-manager hooks in {hooks_path}")
PY
