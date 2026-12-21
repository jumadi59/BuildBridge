#!/bin/sh
# Installs jbb-agent as a per-user LaunchAgent (macOS). Re-runnable; prints what it does.
# Usage: install-agent.sh <path-to-jbb-agent-binary> [-- extra run args, e.g. --backup-dir /Volumes/Backup/jbb]
# Does NOT store any Apple credentials: use `jbb-agent signing add` afterwards.
set -eu
[ "$(uname -s)" = "Darwin" ] || { echo "macOS only" >&2; exit 1; }
SRC=${1:?usage: install-agent.sh <jbb-agent binary> [-- extra args]}
shift
[ "${1:-}" = "--" ] && shift
DEST=/usr/local/bin/jbb-agent
LABEL=dev.jumbox.jbb-agent
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
LOGS="$HOME/Library/Logs/JBB"
ROOT="$HOME/Library/Application Support/JumboxBuildBridge"

echo "installing binary -> $DEST (sudo may prompt)"
sudo mkdir -p "$(dirname "$DEST")"
sudo install -m 0755 "$SRC" "$DEST"
mkdir -p "$LOGS" "$HOME/Library/LaunchAgents" "$ROOT"
chmod 700 "$ROOT"
"$DEST" --root "$ROOT" launch-agent --binary "$DEST" --log-dir "$LOGS" -- "$@" > "$PLIST"
plutil -lint "$PLIST"
DOMAIN="gui/$(id -u)"
launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
# bootout is asynchronous: wait until the old job is really gone, otherwise bootstrap fails with "Input/output error".
n=0
while launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1 && [ $n -lt 15 ]; do sleep 1; n=$((n + 1)); done
ok=0
for try in 1 2 3 4 5; do
  if launchctl bootstrap "$DOMAIN" "$PLIST"; then ok=1; break; fi
  echo "bootstrap attempt $try failed, retrying..." >&2
  sleep 2
done
if [ $ok -ne 1 ]; then
  echo "could not load the agent. Check: launchctl print $DOMAIN/$LABEL ; tail $LOGS/agent.err.log" >&2
  exit 1
fi
echo "agent loaded. logs: $LOGS ; stop: launchctl bootout gui/$(id -u)/$LABEL"
