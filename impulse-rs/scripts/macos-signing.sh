#!/usr/bin/env bash
# Developer ID signing and notarization helpers for the Impulse.app release job.
#
# Usage (from impulse-rs/, in GitHub Actions):
#   scripts/macos-signing.sh detect                  decide sign/notarize from the env below
#   scripts/macos-signing.sh keychain-setup          import the certificate into a temp keychain
#   scripts/macos-signing.sh notarize <dmg> [<app>]  notarize, staple and assess the DMG
#   scripts/macos-signing.sh keychain-cleanup        delete the temp keychain and key files
#
# Inputs come from repository secrets mapped to env vars (see
# impulse-desktop/packaging/macos/SIGNING.md). With none of them set, `detect` reports
# sign=false and the job builds the unsigned DMGs exactly as before. A partial set is an
# error, so a typo never ships an unsigned release by accident.
#
#   Signing:   MACOS_CERTIFICATE_P12_BASE64, MACOS_CERTIFICATE_PASSWORD, APPLE_TEAM_ID
#              MACOS_SIGNING_IDENTITY (optional; default: the keychain's Developer ID
#              Application identity for APPLE_TEAM_ID)
#   Notarize:  APP_STORE_CONNECT_API_KEY_P8_BASE64, APP_STORE_CONNECT_KEY_ID,
#              APP_STORE_CONNECT_ISSUER_ID                       (preferred), or
#              APPLE_ID, APPLE_APP_SPECIFIC_PASSWORD (+ APPLE_TEAM_ID)
#
# `detect` runs anywhere; the other commands need macOS with Xcode command line tools.
# Nothing here prints a secret.
set -euo pipefail

die() { echo "macos-signing: $*" >&2; exit 1; }
note() { echo "macos-signing: $*"; }

github_output() { [[ -n "${GITHUB_OUTPUT:-}" ]] && echo "$1=$2" >> "$GITHUB_OUTPUT"; echo "$1=$2"; }
github_env() { [[ -n "${GITHUB_ENV:-}" ]] && echo "$1=$2" >> "$GITHUB_ENV"; return 0; }

TMP_ROOT="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
KEYCHAIN="${MACOS_SIGNING_KEYCHAIN:-$TMP_ROOT/impulse-signing.keychain-db}"
P8_FILE="$TMP_ROOT/impulse-notary-key.p8"
P12_FILE="$TMP_ROOT/impulse-signing.p12"

# Prints the names of unset variables among its arguments.
missing() { local name; for name in "$@"; do [[ -n "${!name:-}" ]] || echo "$name"; done; }
count_set() { local n=0 name; for name in "$@"; do [[ -n "${!name:-}" ]] && n=$((n + 1)); done; echo "$n"; }

SIGN_VARS=(MACOS_CERTIFICATE_P12_BASE64 MACOS_CERTIFICATE_PASSWORD APPLE_TEAM_ID)
API_VARS=(APP_STORE_CONNECT_API_KEY_P8_BASE64 APP_STORE_CONNECT_KEY_ID APP_STORE_CONNECT_ISSUER_ID)
APPLE_ID_VARS=(APPLE_ID APPLE_APP_SPECIFIC_PASSWORD)

# Which notary credentials are complete: api-key, apple-id or none. Dies on a partial set.
notary_method() {
  local api apple
  api="$(count_set "${API_VARS[@]}")"
  apple="$(count_set "${APPLE_ID_VARS[@]}")"
  if (( api == ${#API_VARS[@]} )); then echo api-key; return; fi
  (( api == 0 )) || die "App Store Connect API key is incomplete; missing: $(missing "${API_VARS[@]}" | xargs)"
  if (( apple == ${#APPLE_ID_VARS[@]} )); then
    [[ -n "${APPLE_TEAM_ID:-}" ]] || die "APPLE_ID notarization also needs APPLE_TEAM_ID"
    echo apple-id; return
  fi
  (( apple == 0 )) || die "Apple ID notarization is incomplete; missing: $(missing "${APPLE_ID_VARS[@]}" | xargs)"
  echo none
}

cmd_detect() {
  local signing method is_release=false notarize=false
  [[ "${GITHUB_REF_TYPE:-}" == "tag" && "${GITHUB_REF_NAME:-}" == v* ]] && is_release=true
  signing="$(count_set "${SIGN_VARS[@]}")"

  if (( signing == 0 )); then
    method="$(notary_method)"
    [[ "$method" == none ]] \
      || die "notarization secrets are set but the signing certificate secrets are not: $(missing "${SIGN_VARS[@]}" | xargs)"
    note "no signing secrets; building unsigned DMGs (Gatekeeper will quarantine a download)"
    github_output sign false
    github_output notarize false
    return
  fi
  (( signing == ${#SIGN_VARS[@]} )) \
    || die "signing secrets are incomplete; missing: $(missing "${SIGN_VARS[@]}" | xargs)"
  [[ "$APPLE_TEAM_ID" =~ ^[A-Z0-9]{10}$ ]] || die "APPLE_TEAM_ID must be the 10-character team ID"

  method="$(notary_method)"
  # Notarize release tags and manual runs. Pull requests only sign, so a routine PR
  # does not wait on Apple's notary service.
  if [[ "$is_release" == true || "${GITHUB_EVENT_NAME:-}" == workflow_dispatch ]]; then
    if [[ "$method" == none ]]; then
      [[ "$is_release" == true ]] && die "release tag ${GITHUB_REF_NAME:-} is signed but has no notarization secrets"
      note "no notarization secrets; this manual run signs without notarizing"
    else
      notarize=true
    fi
  fi
  note "signing with the team ${APPLE_TEAM_ID} certificate; notarize=$notarize (${method})"
  github_output sign true
  github_output notarize "$notarize"
  github_output notary_method "$method"
}

cmd_keychain_setup() {
  [[ "$(uname -s)" == "Darwin" ]] || die "keychain-setup needs macOS"
  local missing_vars
  missing_vars="$(missing "${SIGN_VARS[@]}" | xargs)"
  [[ -z "$missing_vars" ]] || die "missing: $missing_vars"

  local keychain_password existing identity
  keychain_password="$(openssl rand -hex 24)"
  rm -f "$KEYCHAIN"
  security create-keychain -p "$keychain_password" "$KEYCHAIN"
  security set-keychain-settings -lut 21600 "$KEYCHAIN"
  security unlock-keychain -p "$keychain_password" "$KEYCHAIN"

  umask 077
  printf '%s' "$MACOS_CERTIFICATE_P12_BASE64" | base64 --decode > "$P12_FILE" \
    || die "MACOS_CERTIFICATE_P12_BASE64 is not valid base64"
  security import "$P12_FILE" -k "$KEYCHAIN" -f pkcs12 -P "$MACOS_CERTIFICATE_PASSWORD" \
    -T /usr/bin/codesign -T /usr/bin/security >/dev/null \
    || die "could not import the .p12 (wrong MACOS_CERTIFICATE_PASSWORD?)"
  rm -f "$P12_FILE"
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" \
    "$KEYCHAIN" >/dev/null

  # codesign needs the Developer ID intermediate to build the chain. Import Apple's
  # published G2 intermediate when the runner image does not already trust it.
  if ! security find-certificate -c "Developer ID Certification Authority" >/dev/null 2>&1 \
    && ! security find-certificate -c "Developer ID Certification Authority" "$KEYCHAIN" >/dev/null 2>&1; then
    note "importing the Developer ID G2 intermediate certificate"
    curl --fail --silent --show-error --location \
      https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer -o "$TMP_ROOT/DeveloperIDG2CA.cer"
    security import "$TMP_ROOT/DeveloperIDG2CA.cer" -k "$KEYCHAIN" >/dev/null
  fi

  # Put the temp keychain first in the user search list so codesign finds the identity.
  existing="$(security list-keychains -d user | sed -e 's/^[[:space:]]*"//' -e 's/"$//')"
  # shellcheck disable=SC2086 # one keychain path per line, none with spaces on runners
  security list-keychains -d user -s "$KEYCHAIN" $existing

  if [[ -n "${MACOS_SIGNING_IDENTITY:-}" ]]; then
    security find-identity -v -p codesigning "$KEYCHAIN" | grep -F -- "$MACOS_SIGNING_IDENTITY" >/dev/null \
      || die "MACOS_SIGNING_IDENTITY is not a valid signing identity in the imported certificate"
    identity="$MACOS_SIGNING_IDENTITY"
  else
    identity="$(security find-identity -v -p codesigning "$KEYCHAIN" \
      | grep -F "Developer ID Application" | grep -F "($APPLE_TEAM_ID)" | awk 'NR == 1 { print $2 }')"
    [[ -n "$identity" ]] \
      || die "the .p12 has no valid Developer ID Application identity for team $APPLE_TEAM_ID"
  fi
  github_env MACOS_SIGNING_IDENTITY "$identity"
  github_env MACOS_SIGNING_KEYCHAIN "$KEYCHAIN"
  note "keychain ready; signing identity $identity"
}

notary_auth() {
  local method
  method="$(notary_method)"
  case "$method" in
    api-key)
      umask 077
      printf '%s' "$APP_STORE_CONNECT_API_KEY_P8_BASE64" | base64 --decode > "$P8_FILE" \
        || die "APP_STORE_CONNECT_API_KEY_P8_BASE64 is not valid base64"
      NOTARY_AUTH=(--key "$P8_FILE" --key-id "$APP_STORE_CONNECT_KEY_ID"
        --issuer "$APP_STORE_CONNECT_ISSUER_ID") ;;
    apple-id)
      NOTARY_AUTH=(--apple-id "$APPLE_ID" --password "$APPLE_APP_SPECIFIC_PASSWORD"
        --team-id "$APPLE_TEAM_ID") ;;
    *) die "no notarization secrets are set" ;;
  esac
}

json_field() {
  python3 -c 'import json, sys
try:
    print(json.load(open(sys.argv[1])).get(sys.argv[2], ""))
except Exception:
    print("")' "$1" "$2"
}

cmd_notarize() {
  [[ "$(uname -s)" == "Darwin" ]] || die "notarize needs macOS"
  local dmg="${1:?usage: notarize <dmg> [<app>]}" app="${2:-}" result status id
  [[ -f "$dmg" ]] || die "no DMG at $dmg"
  codesign --verify --strict --verbose=2 "$dmg" || die "$dmg is not signed; sign it before notarizing"
  if [[ -n "${APPLE_TEAM_ID:-}" ]]; then
    codesign --display --verbose=2 "$dmg" 2>&1 | grep -q "^TeamIdentifier=$APPLE_TEAM_ID\$" \
      || die "$dmg is not signed by team $APPLE_TEAM_ID"
  fi

  notary_auth
  result="$TMP_ROOT/impulse-notary-$(basename "$dmg").json"
  note "submitting $(basename "$dmg") to Apple's notary service (waits up to 30 minutes)"
  xcrun notarytool submit "$dmg" "${NOTARY_AUTH[@]}" --wait --timeout 30m \
    --output-format json > "$result" || true
  status="$(json_field "$result" status)"
  id="$(json_field "$result" id)"
  status="${status:-unknown}"
  note "notary status: $status (submission ${id:-unknown})"
  if [[ "$status" != "Accepted" ]]; then
    cat "$result" >&2 || true
    if [[ -n "$id" ]]; then
      xcrun notarytool log "$id" "${NOTARY_AUTH[@]}" >&2 || true
    fi
    die "notarization of $(basename "$dmg") was not accepted"
  fi

  xcrun stapler staple "$dmg"
  xcrun stapler validate "$dmg"
  spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"
  if [[ -n "$app" ]]; then
    # The app inside the DMG was notarized with it; Gatekeeper checks it online.
    spctl --assess --type execute --verbose=2 "$app"
  fi
  rm -f "$P8_FILE"
}

cmd_keychain_cleanup() {
  rm -f "$P8_FILE" "$P12_FILE" "$TMP_ROOT/DeveloperIDG2CA.cer"
  if [[ "$(uname -s)" == "Darwin" && -f "$KEYCHAIN" ]]; then
    security delete-keychain "$KEYCHAIN" || true
  fi
  note "signing material removed"
}

case "${1:-}" in
  detect) cmd_detect ;;
  keychain-setup) cmd_keychain_setup ;;
  notarize) shift; cmd_notarize "$@" ;;
  keychain-cleanup) cmd_keychain_cleanup ;;
  -h|--help|"") sed -n '2,23p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; [[ -n "${1:-}" ]] ;;
  *) die "unknown command: $1" ;;
esac
