#!/usr/bin/env bash
# Build the Dioxus desktop cockpit as a macOS Impulse.app bundle and a DMG.
#
# Usage (from anywhere):
#   impulse-rs/scripts/build-macos-app.sh [--target <triple>] [--version <x.y.z>]
#       [--out <dir>] [--skip-dmg] [--codesign-identity <identity>] [--entitlements <plist>]
#
# Output, under --out (default: $CARGO_TARGET_DIR/macos-bundle/<target>):
#   Impulse.app                  cockpit, with impulse-rs and ion beside it in Contents/MacOS
#   Impulse-macos-<arch>.dmg     compressed disk image with an /Applications link
#
# Needs macOS with Xcode command line tools (hdiutil, plutil, lipo) and cargo. It installs
# nothing. It does not sign unless --codesign-identity is given ("-" = ad-hoc). With a real
# identity (a Developer ID Application name or SHA-1 hash in the keychain) it signs every
# binary with the hardened runtime and a secure timestamp, applies --entitlements (default:
# impulse-desktop/packaging/macos/Impulse.entitlements) to the app, and signs the DMG.
# It never notarizes; scripts/macos-signing.sh notarize does that in CI.
# Run scripts/smoke-macos-app.sh on the result before shipping it.
set -euo pipefail

die() { echo "build-macos-app: $*" >&2; exit 1; }

[[ "$(uname -s)" == "Darwin" ]] || die "macOS is required (hdiutil, plutil, lipo)."

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
DESKTOP_DIR="$WORKSPACE_DIR/impulse-desktop"
PACKAGING_DIR="$DESKTOP_DIR/packaging/macos"
XTERM_DIR="$DESKTOP_DIR/assets/vendor/xterm"

TARGET=""
VERSION=""
OUT_DIR=""
SKIP_DMG=0
CODESIGN_IDENTITY=""
ENTITLEMENTS=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --target) TARGET="${2:?--target needs a value}"; shift 2 ;;
    --version) VERSION="${2:?--version needs a value}"; shift 2 ;;
    --out) OUT_DIR="${2:?--out needs a value}"; shift 2 ;;
    --skip-dmg) SKIP_DMG=1; shift ;;
    --codesign-identity) CODESIGN_IDENTITY="${2:?--codesign-identity needs a value}"; shift 2 ;;
    --entitlements) ENTITLEMENTS="${2:?--entitlements needs a value}"; shift 2 ;;
    -h|--help) sed -n '2,18p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

if [[ -z "$TARGET" ]]; then
  TARGET="$(rustc -vV | sed -n 's/^host: //p')"
fi
case "$TARGET" in
  aarch64-apple-darwin) ARCH=aarch64; LIPO_ARCH=arm64 ;;
  x86_64-apple-darwin) ARCH=x86_64; LIPO_ARCH=x86_64 ;;
  *) die "unsupported target: $TARGET (aarch64-apple-darwin or x86_64-apple-darwin)" ;;
esac

if [[ -z "$VERSION" ]]; then
  VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$DESKTOP_DIR/Cargo.toml" | head -n 1)"
fi
[[ "$VERSION" =~ ^[0-9]+(\.[0-9]+){0,2}([-+][0-9A-Za-z.-]+)?$ ]] || die "bad version: '$VERSION'"
# CFBundleVersion takes digits and dots only.
BUNDLE_VERSION="${VERSION%%[-+]*}"

CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WORKSPACE_DIR/target}"
export CARGO_TARGET_DIR
OUT_DIR="${OUT_DIR:-$CARGO_TARGET_DIR/macos-bundle/$TARGET}"
RELEASE_DIR="$CARGO_TARGET_DIR/$TARGET/release"
APP="$OUT_DIR/Impulse.app"
DMG="$OUT_DIR/Impulse-macos-$ARCH.dmg"

for asset in xterm.js addon-fit.js xterm.css; do
  [[ -s "$XTERM_DIR/$asset" ]] \
    || die "missing vendored xterm asset $XTERM_DIR/$asset (npm run vendor:xterm in impulse-desktop)"
done
for file in Info.plist Impulse.icns; do
  [[ -s "$PACKAGING_DIR/$file" ]] || die "missing $PACKAGING_DIR/$file"
done
ENTITLEMENTS="${ENTITLEMENTS:-$PACKAGING_DIR/Impulse.entitlements}"
if [[ -n "$CODESIGN_IDENTITY" ]]; then
  [[ -s "$ENTITLEMENTS" ]] || die "missing entitlements $ENTITLEMENTS"
  plutil -lint "$ENTITLEMENTS" >/dev/null || die "entitlements $ENTITLEMENTS do not lint"
fi

echo "==> Building impulse-desktop, impulse-rs and ion for $TARGET (version $VERSION)"
cd "$WORKSPACE_DIR"
cargo build --locked --release --target "$TARGET" \
  -p impulse-desktop --features desktop-app --bin impulse-desktop
cargo build --locked --release --target "$TARGET" \
  -p impulse-rs --bin impulse-rs --bin ion

echo "==> Assembling $APP"
mkdir -p "$OUT_DIR"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/assets/vendor"
for bin in impulse-desktop impulse-rs ion; do
  [[ -x "$RELEASE_DIR/$bin" ]] || die "cargo did not produce $RELEASE_DIR/$bin"
  cp "$RELEASE_DIR/$bin" "$APP/Contents/MacOS/$bin"
done
sed "s/__VERSION__/$BUNDLE_VERSION/g" "$PACKAGING_DIR/Info.plist" > "$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist" >/dev/null
printf 'APPL????' > "$APP/Contents/PkgInfo"
cp "$PACKAGING_DIR/Impulse.icns" "$APP/Contents/Resources/Impulse.icns"
# dioxus-desktop serves /assets/... from Contents/Resources inside a macOS bundle.
cp -R "$XTERM_DIR" "$APP/Contents/Resources/assets/vendor/xterm"

echo "==> Inspecting bundle"
executable="$(plutil -extract CFBundleExecutable raw -o - "$APP/Contents/Info.plist")"
[[ "$executable" == "impulse-desktop" ]] || die "CFBundleExecutable is '$executable'"
for bin in impulse-desktop impulse-rs ion; do
  archs="$(lipo -archs "$APP/Contents/MacOS/$bin")"
  [[ "$archs" == "$LIPO_ARCH" ]] || die "$bin is built for '$archs', expected $LIPO_ARCH"
done

if [[ -n "$CODESIGN_IDENTITY" ]]; then
  echo "==> Signing with identity '$CODESIGN_IDENTITY'"
  timestamp=(--timestamp)
  [[ "$CODESIGN_IDENTITY" == "-" ]] && timestamp=(--timestamp=none)
  # Inside out: the companion binaries first, then the bundle (which signs impulse-desktop
  # with the app's entitlements). No --deep: it would apply the app entitlements everywhere.
  codesign --force --options runtime "${timestamp[@]}" --sign "$CODESIGN_IDENTITY" \
    "$APP/Contents/MacOS/impulse-rs" "$APP/Contents/MacOS/ion"
  codesign --force --options runtime "${timestamp[@]}" --entitlements "$ENTITLEMENTS" \
    --sign "$CODESIGN_IDENTITY" "$APP"
  codesign --verify --deep --strict --verbose=2 "$APP"
  for bin in impulse-desktop impulse-rs ion; do
    codesign --display --verbose=2 "$APP/Contents/MacOS/$bin" 2>&1 | grep -q 'flags=.*runtime' \
      || die "$bin is not signed with the hardened runtime"
  done
else
  echo "==> Not signing (no --codesign-identity); Gatekeeper quarantines a downloaded copy"
fi

if [[ "$SKIP_DMG" -eq 0 ]]; then
  echo "==> Creating $DMG"
  staging="$(mktemp -d "${TMPDIR:-/tmp}/impulse-dmg.XXXXXX")"
  trap 'rm -rf "$staging"' EXIT
  cp -R "$APP" "$staging/Impulse.app"
  ln -s /Applications "$staging/Applications"
  rm -f "$DMG"
  hdiutil create -quiet -volname "Impulse $VERSION" -srcfolder "$staging" \
    -fs HFS+ -format UDZO -ov "$DMG"
  hdiutil verify -quiet "$DMG"
  if [[ -n "$CODESIGN_IDENTITY" && "$CODESIGN_IDENTITY" != "-" ]]; then
    echo "==> Signing $DMG"
    codesign --force --timestamp --sign "$CODESIGN_IDENTITY" "$DMG"
    codesign --verify --strict --verbose=2 "$DMG"
  fi
fi

echo
echo "App: $APP ($(du -sh "$APP" | cut -f1))"
if [[ "$SKIP_DMG" -eq 0 ]]; then
  echo "DMG: $DMG ($(du -h "$DMG" | cut -f1))"
  echo "SHA-256: $(shasum -a 256 "$DMG" | cut -d' ' -f1)"
fi
