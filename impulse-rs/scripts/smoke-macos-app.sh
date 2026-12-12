#!/usr/bin/env bash
# Inspect and launch a packaged Impulse.app, failing unless the real Dioxus cockpit starts,
# stays up, reports the live host bridge, and loads its local xterm assets.
#
# Usage:
#   impulse-rs/scripts/smoke-macos-app.sh <path/to/Impulse.app> [--timeout <seconds>]
#
# The launch uses a throwaway IMPULSE_HOME, so it reads and writes nothing under ~/.impulse.
# It sets IMPULSE_DESKTOP_LAUNCH_PROBE (see impulse-desktop/src/launch_probe.rs), waits for the
# in-webview report, checks the process is still running, then stops the app.
set -euo pipefail

die() { echo "smoke-macos-app: FAIL: $*" >&2; exit 1; }

[[ "$(uname -s)" == "Darwin" ]] || die "macOS is required."
[[ $# -ge 1 ]] || die "usage: $0 <path/to/Impulse.app> [--timeout <seconds>]"

APP="$(cd "$1" && pwd)"
shift
TIMEOUT=45
while [[ $# -gt 0 ]]; do
  case "$1" in
    --timeout) TIMEOUT="${2:?--timeout needs a value}"; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done

echo "==> Inspecting $APP"
plist="$APP/Contents/Info.plist"
[[ -f "$plist" ]] || die "no Contents/Info.plist"
plutil -lint "$plist" >/dev/null || die "Info.plist does not lint"
executable="$(plutil -extract CFBundleExecutable raw -o - "$plist")"
icon="$(plutil -extract CFBundleIconFile raw -o - "$plist")"
[[ -x "$APP/Contents/MacOS/$executable" ]] || die "CFBundleExecutable $executable is missing"
[[ -s "$APP/Contents/Resources/$icon.icns" ]] || die "icon $icon.icns is missing"
for companion in impulse-rs ion; do
  [[ -x "$APP/Contents/MacOS/$companion" ]] || die "companion binary $companion is missing"
done
for asset in xterm.js addon-fit.js xterm.css; do
  [[ -s "$APP/Contents/Resources/assets/vendor/xterm/$asset" ]] || die "xterm asset $asset is missing"
done
"$APP/Contents/MacOS/impulse-rs" --help >/dev/null || die "bundled impulse-rs --help failed"
"$APP/Contents/MacOS/impulse-rs" daemon --help >/dev/null || die "bundled impulse-rs daemon --help failed"

work="$(mktemp -d "${TMPDIR:-/tmp}/impulse-smoke.XXXXXX")"
report="$work/launch-probe.json"
log="$work/impulse-desktop.log"
pid=""
cleanup() {
  if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    for _ in $(seq 1 50); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill -9 "$pid" 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

echo "==> Launching $executable (timeout ${TIMEOUT}s)"
mkdir -p "$work/home"
(
  cd "$work"
  IMPULSE_HOME="$work/home" IMPULSE_DESKTOP_LAUNCH_PROBE="$report" \
    exec "$APP/Contents/MacOS/$executable"
) >"$log" 2>&1 &
pid=$!

deadline=$((SECONDS + TIMEOUT))
while [[ ! -s "$report" ]]; do
  if ! kill -0 "$pid" 2>/dev/null; then
    wait "$pid" 2>/dev/null && status=0 || status=$?
    pid=""
    echo "--- app log ---" >&2; tail -n 40 "$log" >&2 || true
    die "app exited (status $status) before the launch probe reported"
  fi
  if (( SECONDS >= deadline )); then
    echo "--- app log ---" >&2; tail -n 40 "$log" >&2 || true
    die "no launch probe report within ${TIMEOUT}s"
  fi
  sleep 0.25
done

echo "==> Launch probe report"
cat "$report"; echo
grep -q '"passed":true' "$report" || {
  echo "--- app log ---" >&2; tail -n 40 "$log" >&2 || true
  die "launch probe did not pass (live bridge status or local xterm assets missing)"
}

sleep 2
kill -0 "$pid" 2>/dev/null || die "app exited right after the launch probe passed"

echo "PASS: $APP launched, reported the live Dioxus bridge, and loaded local xterm assets"
