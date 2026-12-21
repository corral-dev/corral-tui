#!/usr/bin/env bash
# Sign a staged macOS Corral host; never change the running or installed executable.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "Usage: sign-local-host.sh STAGED_BINARY EXISTING_BINARY" >&2
  exit 2
fi
stage=$1
existing=$2
identifier=com.caozc.corral.cli
metadata() { /usr/bin/codesign -dv --verbose=4 "$1" 2>&1 || true; }
team() { sed -n 's/^TeamIdentifier=//p' | grep -v '^not set$' || true; }
developer_id() { grep -q '^Authority=Developer ID Application:' <<<"$1"; }
verify_developer_id() {
  /usr/bin/codesign --verify --strict -R='anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists' "$1"
}
fail() { echo "$*" >&2; exit 1; }

old=$([[ -f "$existing" ]] && metadata "$existing" || true)
new=$(metadata "$stage")
old_team=$(team <<<"$old")
check_existing_identity() {
  local metadata="$1" new_team old_requirement
  new_team=$(team <<<"$metadata")
  [[ -n "$new_team" ]] || fail "Corral host Developer ID signature has no team."
  [[ -z "$old_team" || "$new_team" == "$old_team" ]] ||
    fail "Refusing to change the installed Corral host signing team."
  if developer_id "$old"; then
    old_requirement=$(/usr/bin/codesign -dr- "$existing" 2>&1 | sed -n 's/^designated => //p')
    [[ -n "$old_requirement" ]] || fail "Cannot read installed Corral host requirement."
    /usr/bin/codesign --verify --strict -R="$old_requirement" "$stage" ||
      fail "Refusing to replace Corral host with a different designated identity."
  fi
}

if [[ "${CORRAL_CLI_SIGN_ADHOC:-0}" == 1 ]]; then
  [[ -z "$old_team" ]] || fail "Refusing ad hoc signing over an installed team-signed Corral host."
  echo "Warning: ad hoc-only development install. macOS may ask for Local Network access again after rebuilding." >&2
  /usr/bin/codesign --force --identifier "$identifier" --sign - "$stage"
  /usr/bin/codesign --verify --strict "$stage"
  exit 0
fi

# A distribution-signed archive keeps its signing identity, timestamp and requirements.
if developer_id "$new" && grep -Fxq "Identifier=$identifier" <<<"$new" &&
   verify_developer_id "$stage"; then
  check_existing_identity "$new"
  exit 0
fi

requested=${CORRAL_CLI_CODESIGN_IDENTITY:-Developer ID Application}
identities=$(/usr/bin/security find-identity -v -p codesigning)
matches=$(awk -v selection="$requested" '
  /"Developer ID Application:/ && index($0, selection) {print $2}
' <<<"$identities")
count=$(grep -c . <<<"$matches" || true)
if [[ "$count" -eq 1 ]]; then
  /usr/bin/codesign --force --options runtime --timestamp=none \
    --identifier "$identifier" --sign "$matches" "$stage"
  new=$(metadata "$stage")
  developer_id "$new" || fail "Expected a Developer ID signature on Corral host."
  verify_developer_id "$stage"
  check_existing_identity "$new"
elif [[ "$count" -gt 1 ]]; then
  fail "Multiple Developer ID identities match. Set CORRAL_CLI_CODESIGN_IDENTITY to the intended identity."
elif [[ -n "$old_team" || -n "${CORRAL_CLI_CODESIGN_IDENTITY:-}" ]]; then
  fail "Developer ID unavailable. Not replacing the installed Corral host."
else
  fail "Developer ID unavailable. For ad hoc-only development without an existing team-signed host, explicitly set CORRAL_CLI_SIGN_ADHOC=1."
fi
