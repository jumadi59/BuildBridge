#!/bin/sh
# Stops and removes the LaunchAgent. Keeps the data root and signing profiles untouched.
set -eu
LABEL=dev.jumbox.jbb-agent
launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
rm -f "$HOME/Library/LaunchAgents/$LABEL.plist"
echo "removed LaunchAgent. Data kept in ~/Library/Application Support/JumboxBuildBridge"
