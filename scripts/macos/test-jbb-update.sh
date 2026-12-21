#!/bin/sh
# Offline updater regression tests for macOS. No real install, launchd or GitHub calls.
set -eu
script=$(dirname "$0")/jbb-update.sh
test "$(uname -s)" = Darwin && test "$(uname -m)" = arm64 || exit 77
sandbox=$(mktemp -d /tmp/jbb-update-test.XXXXXXXX)
trap 'rm -rf "$sandbox"' EXIT
export HOME="$sandbox/home" JBB_BIN_DIR="$sandbox/bin" TMPDIR="$sandbox/tmp"
export PATH="$sandbox/mock:/usr/bin:/bin" FIXTURE="$sandbox/fixture" JBB_SETTLE_SECONDS=0
mkdir -p "$HOME/Library/LaunchAgents" "$HOME/Desktop" "$JBB_BIN_DIR" "$TMPDIR" "$sandbox/mock" "$FIXTURE"
plist="$HOME/Library/LaunchAgents/dev.jumbox.jbb-agent.plist"
echo original > "$plist"
echo preserve > "$JBB_BIN_DIR/jbb"
echo old > "$JBB_BIN_DIR/jbb-agent"
cat > "$FIXTURE/jbb-agent" <<'SH'
#!/bin/sh
case $1 in
  --version) echo "jbb-agent 0.1.0-beta.1" ;;
  --help) exit 0 ;;
  *) exit 1 ;;
esac
SH
name=jbb-v0.1.0-beta.1-macos-arm64-worker.zip
(cd "$FIXTURE" && zip -q "$name" jbb-agent && shasum -a 256 "$name" > SHA256SUMS)
cat > "$FIXTURE/releases" <<'JSON'
[{"tag_name":"v1.0.0","prerelease":false},
 {"tag_name":"v2.0.0-beta.4","prerelease":true,"draft":true},
 {"tag_name":"v0.1.0-beta.1","prerelease":true,"draft":false,"published_at":"2026-01-01T00:00:00Z"}]
JSON
cat > "$sandbox/mock/curl" <<'SH'
#!/bin/sh
set -eu
while [ "$1" != -o ]; do shift; done
case $3 in
  https://api.github.com/repos/jumadi59/JumboxBuildBridgeReleases/releases\?*) cp "$FIXTURE/releases" "$2" ;;
  https://github.com/jumadi59/JumboxBuildBridgeReleases/releases/download/v0.1.0-beta.1/*) cp "$FIXTURE/${3##*/}" "$2" ;;
  *) exit 1 ;;
esac
SH
cat > "$sandbox/mock/sudo" <<'SH'
#!/bin/sh
echo sudo >> "$FIXTURE/events"
case $1 in mkdir|install) exec "$@" ;; *) exit 1 ;; esac
SH
cat > "$sandbox/mock/launchctl" <<'SH'
#!/bin/sh
case $1 in
  print) test -e "$FIXTURE/running" || exit 1; printf 'state = running\npid = 123\n' ;;
  bootout) echo stop >> "$FIXTURE/events"; rm -f "$FIXTURE/running" ;;
  bootstrap) touch "$FIXTURE/running" ;;
  *) exit 1 ;;
esac
SH
printf '#!/bin/sh\necho arm64\n' > "$sandbox/mock/lipo"
printf '#!/bin/sh\necho 1\n' > "$sandbox/mock/sqlite3"
printf '#!/bin/sh\nexit 0\n' > "$sandbox/mock/sleep"
cat > "$sandbox/mock/gh" <<'SH'
#!/bin/sh
set -eu
case "$1 $2" in
  "auth status") exit 0 ;;
  "run list") if [ -f "$FIXTURE/requested" ]; then echo 2; else echo 1; fi ;;
  "workflow run") touch "$FIXTURE/requested" ;;
  "run view") echo "completed success" ;;
  "api repos/"*/actions/runs/2/artifacts) printf '7\t%s\n' "$(stat -f %z "$FIXTURE/artifact.zip")" ;;
  "api repos/"*/actions/artifacts/7/zip) cat "$FIXTURE/artifact.zip" ;;
  *) exit 1 ;;
esac
SH
chmod +x "$sandbox/mock/"*
touch "$FIXTURE/running"
sh "$script" --check > "$FIXTURE/log" 2>&1
grep -q 'MB received' "$FIXTURE/log"
bytes=$(stat -f %z "$FIXTURE/$name")
sed 's/"draft":false/"draft":false,"assets":[{"name":"'"$name"'","size":'"$bytes"'}]/' "$FIXTURE/releases" > "$FIXTURE/full"
cp "$FIXTURE/full" "$FIXTURE/releases"
sh "$script" --check > "$FIXTURE/log" 2>&1
grep -q 'Download  .*0%  0.00 /' "$FIXTURE/log"
grep -q "100% .*($bytes bytes)" "$FIXTURE/log"
sed 's/"size":[0-9]*/"size":1/' "$FIXTURE/full" > "$FIXTURE/releases"
if sh "$script" --check > "$FIXTURE/log" 2>&1; then exit 1; fi
grep -q 'download size mismatch' "$FIXTURE/log"
mv "$FIXTURE/full" "$FIXTURE/releases"
test ! -f "$FIXTURE/events"
cp "$FIXTURE/SHA256SUMS" "$FIXTURE/good"
sed 's/^[0-9a-f]*/0000000000000000000000000000000000000000000000000000000000000000/' "$FIXTURE/good" > "$FIXTURE/SHA256SUMS"
if sh "$script" > "$FIXTURE/log" 2>&1; then exit 1; fi
grep -q 'checksum mismatch' "$FIXTURE/log"
mv "$FIXTURE/good" "$FIXTURE/SHA256SUMS"
db="$HOME/Library/Application Support/JumboxBuildBridge/db"
mkdir -p "$db"
touch "$db/jbb.sqlite3"
if sh "$script" > "$FIXTURE/log" 2>&1; then exit 1; fi
grep -q 'busy' "$FIXTURE/log"
test ! -f "$FIXTURE/events"
test "$(cat "$JBB_BIN_DIR/jbb-agent")" = old
rm "$db/jbb.sqlite3"
sh "$script"
cmp "$JBB_BIN_DIR/jbb-agent" "$FIXTURE/jbb-agent"
cmp "$JBB_BIN_DIR/jbb-update" "$script"
"$JBB_BIN_DIR/jbb-update"
test ! -f "$FIXTURE/requested"
(cd "$FIXTURE" && cp SHA256SUMS "$name.sha256" && zip -q artifact.zip "$name" "$name.sha256")
JBB_REPO=example/fixture sh "$script" --build > "$FIXTURE/log" 2>&1
grep -q "100% .*($(stat -f %z "$FIXTURE/artifact.zip") bytes)" "$FIXTURE/log"
test "$(grep -c stop "$FIXTURE/events")" = 1
test "$(cat "$JBB_BIN_DIR/jbb")" = preserve
test "$(cat "$plist")" = original
echo "PASS progress, size and checksum checks, simulated Actions, busy guard, worker update, CLI and plist preservation, no-op"
