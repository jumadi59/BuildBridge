#!/bin/sh
# Update the Apple Silicon worker from the public Jumbox Build Bridge beta releases.
#   jbb-update                 verify and install the latest public beta worker
#   jbb-update --check         verify the beta without installing or restarting
#   jbb-update --install-updater  install just this command and its Desktop shortcut
#   jbb-update --build         use a compatible workflow (requires JBB_REPO and gh)
#   jbb-update --force         restart even if busy
#   jbb-update -- <args>       rewrite the LaunchAgent with these run arguments
# Existing LaunchAgent settings and any separate Mac CLI are otherwise preserved.
# No GitHub login is required for public releases.
set -eu
unset UNZIP UNZIPOPT
PUBLIC=jumadi59/JumboxBuildBridgeReleases

REPO=${JBB_REPO:-}
BIN=${JBB_BIN_DIR:-/usr/local/bin}
LABEL=dev.jumbox.jbb-agent
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
LOGS="$HOME/Library/Logs/JBB"
ROOT="$HOME/Library/Application Support/JumboxBuildBridge"

say() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

latest_run() {
  # $1: extra `gh run list` filter
  # shellcheck disable=SC2086
  gh run list -R "$REPO" --workflow release.yml --branch main $1 --limit 1 \
    --json databaseId --jq '.[0].databaseId // empty'
}

macos_job() {
  # "<status> <conclusion>" of the macOS job of run $1
  gh run view "$1" -R "$REPO" --json jobs \
    --jq '.jobs[] | select(.name | contains("macos")) | .status + " " + (.conclusion // "")'
}

download() {
  curl -q -fsSL --proto '=https' --proto-redir '=https' --retry 2 --connect-timeout 15 \
    --max-time 120 -o "$2" "$1" || die "release download failed; check connectivity and GitHub rate limits"
}

progress() {
  LC_ALL=C awk -v received="$1" -v total="$2" -v done="$3" 'BEGIN {
    if (total > 0) {
      percent = int(100 * received / total)
      if (!done && percent >= 100) percent = 99
      printf "%3d%%  %.2f / %.2f MB", percent, received / 1e6, total / 1e6
    } else {
      printf "%.2f MB received", received / 1e6
    }
    if (done) printf "  (%s bytes)", received
  }'
}

# Keep the transfer in the foreground so its error status and retries are preserved.
transfer() {
  file=$1
  size=$2
  shift 2
  case $size in ''|*[!0-9]*) size=0 ;; esac
  if [ -t 2 ]; then
    (
      while :; do
        received=$(stat -f %z "$file" 2>/dev/null || echo 0)
        printf '\r==> Download  %s    ' "$(progress "$received" "$size" 0)" >&2
        sleep 0.25
      done
    ) &
    meter=$!
  else
    say "Download  $(progress 0 "$size" 0)"
  fi
  status=0
  "$@" || status=$?
  stop_meter
  [ "$status" = 0 ] || die "download failed; check connectivity and GitHub rate limits"
  received=$(stat -f %z "$file")
  [ "$size" = 0 ] || [ "$received" = "$size" ] || die "download size mismatch"
  say "Download  $(progress "$received" "$received" 1)"
}

stop_meter() {
  if [ -n "${meter:-}" ]; then
    kill "$meter" 2>/dev/null || true
    wait "$meter" 2>/dev/null || true
    meter=
    printf '\r\033[K' >&2
  fi
}

public_beta() {
  # /releases/latest excludes prereleases. Parse JSON with the system JavaScript runtime.
  download "https://api.github.com/repos/$PUBLIC/releases?per_page=100" "$TMP/releases.json"
  info=$(osascript -l JavaScript - "$TMP/releases.json" <<'JS'
ObjC.import("Foundation")
function run(argv) {
  const json = $.NSString.stringWithContentsOfFileEncodingError(argv[0], $.NSUTF8StringEncoding, null).js
  const releases = JSON.parse(json).filter(r => !r.draft && r.prerelease &&
    /^v[0-9]+\.[0-9]+\.[0-9]+-beta\.[0-9]+$/.test(r.tag_name))
  releases.sort((a, b) => Date.parse(b.published_at) - Date.parse(a.published_at))
  if (!releases.length) return ""
  const tag = releases[0].tag_name
  const worker = (releases[0].assets || []).find(a => a.name === "jbb-" + tag + "-macos-arm64-worker.zip")
  return tag + " " + (worker ? worker.size : 0)
}
JS
  ) || die "cannot read the public release list"
  [ -n "$info" ] || die "no published beta found"
  tag=${info%% *}
  name="jbb-$tag-macos-arm64-worker.zip"
  base="https://github.com/$PUBLIC/releases/download/$tag"
  say "downloading macOS worker $tag"
  download "$base/SHA256SUMS" "$TMP/sums"
  transfer "$TMP/$name" "${info#* }" download "$base/$name" "$TMP/$name"
}

actions_beta() {
  [ -n "$REPO" ] || die "--build requires JBB_REPO pointing to a repository with a compatible release.yml"
  command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1 ||
    die "--build requires the GitHub CLI and workflow access"
  build_and_wait
  artifact=$(gh api "repos/$REPO/actions/runs/$RUN/artifacts" --jq \
    '.artifacts[] | select(.name == "jbb-macos-arm64-worker" and (.expired | not)) | [.id,.size_in_bytes] | @tsv')
  [ -n "$artifact" ] || die "no current macOS worker artifact"
  id=$(printf '%s' "$artifact" | cut -f1)
  bytes=$(printf '%s' "$artifact" | cut -f2)
  case $id in ''|*[!0-9]*) die "ambiguous macOS artifact" ;; esac
  say "downloading Actions archive for build $RUN"
  transfer "$TMP/artifact.zip" "$bytes" fetch_artifact
  unzip -q -j "$TMP/artifact.zip" 'jbb-v*-macos-arm64-worker.zip*' -d "$TMP"
  set -- "$TMP"/jbb-v*-macos-arm64-worker.zip
  [ "$#" = 1 ] && [ -f "$1" ] || die "expected one macOS worker archive"
  name=${1##*/}
  tag=${name#jbb-}
  tag=${tag%-macos-arm64-worker.zip}
  cp "$1.sha256" "$TMP/sums"
}

fetch_artifact() {
  gh api "repos/$REPO/actions/artifacts/$id/zip" > "$TMP/artifact.zip"
}

verify_worker() {
  expected=$(awk -v file="$name" '$2 == file { print $1 }' "$TMP/sums")
  [ "${#expected}" = 64 ] && printf '%s\n' "$expected" | grep -Eq '^[0-9a-f]{64}$' ||
    die "missing or ambiguous SHA-256 checksum"
  digest=$(shasum -a 256 "$TMP/$name") || die "could not hash archive"
  [ "${digest%% *}" = "$expected" ] || die "worker archive checksum mismatch"
  mkdir "$TMP/new"
  worker="$TMP/new/jbb-agent"
  # Extract only the expected entry, never paths or symlinks supplied by the ZIP.
  unzip -p "$TMP/$name" jbb-agent > "$worker" || die "cannot extract jbb-agent"
  [ "$(lipo -archs "$worker")" = arm64 ] || die "expected an ARM64 worker"
  chmod 700 "$worker"
  [ "$("$worker" --version)" = "jbb-agent ${tag#v}" ] || die "worker version mismatch"
  "$worker" --help >/dev/null || die "worker cannot run; respect macOS security policy"
  say "$tag passed SHA-256, architecture, version and help checks"
}

# Restarting the agent interrupts a running build or upload.
agent_busy() {
  db="$ROOT/db/jbb.sqlite3"
  [ -f "$db" ] && agent_running || return 1
  jobs=$(sqlite3 -readonly "$db" "select count(*) from jobs where state in \
('RECEIVING','PREFLIGHT','PREPARING','BUILDING','PACKAGING','ARTIFACTS_READY','UPLOADING','DISTRIBUTING')") ||
    die "cannot check for running jobs; use --force to update anyway"
  [ "$jobs" != 0 ]
}

build_and_wait() {
  before=$(latest_run "--event workflow_dispatch")
  say "starting a new build of main"
  gh workflow run release.yml -R "$REPO" --ref main -f mac_smoke=true >/dev/null
  id=$before
  n=0
  while [ "$id" = "$before" ]; do
    n=$((n + 1))
    [ $n -le 30 ] || die "the new build did not show up; check https://github.com/$REPO/actions"
    sleep 4
    id=$(latest_run "--event workflow_dispatch")
  done
  say "waiting for build $id (the macOS job takes a few minutes, Windows about 20)"
  # Only the macOS job matters here: do not wait for (or fail on) the Windows one.
  n=0
  while :; do
    state=$(macos_job "$id") || state=
    case $state in
      "completed success") break ;;
      completed*) die "the macOS build failed: https://github.com/$REPO/actions/runs/$id" ;;
    esac
    n=$((n + 1))
    [ $n -le 180 ] || die "gave up after 60 minutes: https://github.com/$REPO/actions/runs/$id"
    printf '.'
    sleep 20
  done
  printf '\n'
  RUN=$id
}

agent_running() {
  launchctl print "gui/$(id -u)/$LABEL" 2>/dev/null | grep -q 'state = running'
}

agent_pid() {
  launchctl print "gui/$(id -u)/$LABEL" 2>/dev/null | awk '$1 == "pid" { print $3; exit }'
}

# Loads $PLIST and reports success only if the same process is still alive a few seconds later.
start_agent() {
  domain="gui/$(id -u)"
  launchctl bootout "$domain/$LABEL" 2>/dev/null || true
  # bootout is asynchronous: bootstrap fails while the old job still exists.
  n=0
  while launchctl print "$domain/$LABEL" >/dev/null 2>&1 && [ $n -lt 15 ]; do sleep 1; n=$((n + 1)); done
  ok=0
  for _ in 1 2 3 4 5; do
    if launchctl bootstrap "$domain" "$PLIST"; then ok=1; break; fi
    sleep 2
  done
  [ $ok -eq 1 ] || return 1
  sleep 3
  first=$(agent_pid)
  sleep "${JBB_SETTLE_SECONDS:-12}" # longer than launchd's 10 s restart throttle
  agent_running && [ -n "$first" ] && [ "$(agent_pid)" = "$first" ]
}

install_shortcuts() {
  # Never replace this updater with unverified code from a remote branch.
  if ! cmp -s "$SELF" "$BIN/jbb-update" || [ ! -x "$BIN/jbb-update" ]; then
    sudo mkdir -p "$BIN" && sudo install -m 0755 "$SELF" "$BIN/jbb-update" || return 1
  fi
  if [ -d "$HOME/Desktop" ]; then
    {
      echo '#!/bin/sh'
      echo "\"$BIN/jbb-update\""
      echo 'echo; printf "Press Enter to close. "; read -r _'
    } >"$HOME/Desktop/Update JBB.command"
    chmod +x "$HOME/Desktop/Update JBB.command"
  fi
}

main() {
  SELF=$0
  PATH="$PATH:/opt/homebrew/bin:/usr/local/bin"
  check=0
  updater_only=0
  build=0
  rewrite=0
  force=0
  while [ $# -gt 0 ]; do
    case $1 in
      --check) check=1; shift ;;
      --install-updater) updater_only=1; shift ;;
      --build) build=1; shift ;;
      --force) force=1; shift ;;
      --) rewrite=1; shift; break ;;
      -h | --help) sed -n '2,10p' "$SELF"; return 0 ;;
      *) die "unknown option: $1 (see --help)" ;;
    esac
  done

  [ "$(uname -s)" = "Darwin" ] || die "macOS only"
  [ "$(uname -m)" = "arm64" ] || die "the build is for Apple Silicon (arm64) only"
  [ "$(id -u)" -ne 0 ] || die "run without sudo; it asks for the password when needed"
  if [ "$updater_only" = 1 ]; then
    [ "$build$check$force$rewrite" = 0000 ] || die "use --install-updater alone"
    install_shortcuts
    say "installed jbb-update without changing the worker"
    return 0
  fi
  [ "$check" = 0 ] || [ "$build$force$rewrite" = 000 ] || die "use --check alone"

  TMP=$(mktemp -d "${TMPDIR:-/tmp}/jbb-update.XXXXXX")
  meter=
  trap 'stop_meter; rm -rf "$TMP"' EXIT
  trap 'exit 130' INT TERM

  if [ "$build" = 1 ]; then actions_beta; else public_beta; fi
  verify_worker
  if [ "$check" = 1 ]; then
    if cmp -s "$worker" "$BIN/jbb-agent"; then say "already up to date"; else say "worker differs or is not installed"; fi
    return 0
  fi

  if [ $rewrite -eq 0 ] && cmp -s "$worker" "$BIN/jbb-agent" && [ -f "$PLIST" ] && agent_running; then
    install_shortcuts || say "could not create the shortcuts"
    say "already up to date; the agent was not restarted"
    return 0
  fi
  if [ $force -eq 0 ] && agent_busy; then
    die "the agent is busy with a job; nothing was changed. Try again later, or use --force"
  fi

  say "installing to $BIN (sudo may ask for your Mac password)"
  sudo mkdir -p "$BIN"
  if [ -f "$BIN/jbb-agent" ]; then cp "$BIN/jbb-agent" "$TMP/jbb-agent.old"; fi
  sudo install -m 0755 "$worker" "$BIN/jbb-agent"

  mkdir -p "$LOGS" "$HOME/Library/LaunchAgents" "$ROOT"
  chmod 700 "$ROOT"
  had_plist=0
  if [ -f "$PLIST" ]; then had_plist=1; cp "$PLIST" "$TMP/plist.old"; fi
  if [ $rewrite -eq 1 ] || [ $had_plist -eq 0 ]; then
    "$BIN/jbb-agent" --root "$ROOT" launch-agent --binary "$BIN/jbb-agent" --log-dir "$LOGS" -- "$@" >"$TMP/plist.new"
    plutil -lint "$TMP/plist.new" >/dev/null || die "generated LaunchAgent is invalid"
    cp "$TMP/plist.new" "$PLIST"
    say "wrote $PLIST"
  else
    say "keeping your existing LaunchAgent settings"
  fi

  say "starting the agent"
  if ! start_agent; then
    echo "the new agent did not stay running; check the local agent error log" >&2
    if [ -f "$TMP/jbb-agent.old" ]; then
      say "restoring the previous version"
      sudo install -m 0755 "$TMP/jbb-agent.old" "$BIN/jbb-agent"
      if [ $had_plist -eq 1 ]; then
        cp "$TMP/plist.old" "$PLIST"
        if ! start_agent; then
          # A newer version may have migrated the database; the agent keeps a copy from before.
          bak=$(ls -t "$ROOT"/db/jbb.sqlite3.bak-* 2>/dev/null | head -n 1)
          [ -z "$bak" ] || echo "database backup from before the last migration: $bak" >&2
          die "the previous agent does not start either; see $LOGS/agent.err.log"
        fi
        die "update failed; the previous version is running again"
      fi
    fi
    if [ $had_plist -eq 0 ]; then
      # Do not leave a broken LaunchAgent behind for launchd to restart forever.
      launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
      rm -f "$PLIST"
      die "the agent did not start and its LaunchAgent was removed. Fix the arguments and run again"
    fi
    die "the agent is not running; see $LOGS/agent.err.log"
  fi

  install_shortcuts || say "could not create the shortcuts (the update itself succeeded)"
  say "done. Agent is running."
  say "next time: type jbb-update, or double-click 'Update JBB' on the Desktop"
}

main "$@"
