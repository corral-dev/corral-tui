#!/usr/bin/env bash
# Assemble, Developer-ID sign, verify, and atomically install CorralHost.app
# on macOS so launchd (`com.x0c.corral.remote`) always runs from a fixed-path,
# LaunchServices-registered .app bundle with stable Local Network identity.
#
# Usage:
#   package-macos-host-app.sh build <binary_path> <version> <out_app_path> [--timestamp|--no-timestamp]
#   package-macos-host-app.sh install <src_app_path> [dest_app_path]
set -euo pipefail

BUNDLE_ID="com.caozc.corral.host"
DEFAULT_DEST_APP="${CORRAL_HOST_APP_PATH:-${HOME}/Library/Application Support/Corral/CorralHost.app}"
LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
DEV_ID_REQ="identifier \"${BUNDLE_ID}\" and anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"

fail() {
  echo "error: $*" >&2
  exit 1
}

codesign_meta() {
  /usr/bin/codesign -dv --verbose=4 "$1" 2>&1 || true
}

codesign_team() {
  sed -n 's/^TeamIdentifier=//p' <<<"$1" | grep -v '^not set$' | head -n 1 || true
}

codesign_id() {
  sed -n 's/^Identifier=//p' <<<"$1" | head -n 1 || true
}

is_developer_id() {
  grep -q '^Authority=Developer ID Application:' <<<"$1"
}

verify_bundle_dev_id() {
  local app="$1"
  /usr/bin/codesign --verify --deep --strict -R="${DEV_ID_REQ}" "$app" >/dev/null 2>&1
}

check_continuity() {
  local candidate="$1"
  local existing="$2"
  [[ -d "$existing" ]] || return 0
  local old_meta new_meta old_team new_team old_req
  old_meta="$(codesign_meta "$existing")"
  new_meta="$(codesign_meta "$candidate")"
  old_team="$(codesign_team "$old_meta")"
  new_team="$(codesign_team "$new_meta")"
  if is_developer_id "$old_meta"; then
    [[ -n "$new_team" ]] || fail "Refusing to replace Developer ID CorralHost.app with an unsigned/ad-hoc bundle."
    [[ -z "$old_team" || "$old_team" == "$new_team" ]] ||
      fail "Refusing to change CorralHost.app signing team (${old_team} -> ${new_team})."
    old_req="$(/usr/bin/codesign -dr- "$existing" 2>&1 | sed -n 's/^designated => //p')"
    if [[ -n "$old_req" ]] && ! /usr/bin/codesign --verify --deep --strict -R="$old_req" "$candidate" >/dev/null 2>&1; then
      fail "Refusing to replace CorralHost.app with a different designated requirement."
    fi
  fi
}

cmd_build() {
  [[ $# -ge 3 && $# -le 4 ]] || fail "Usage: package-macos-host-app.sh build <binary_path> <version> <out_app_path> [--timestamp|--no-timestamp]"
  local bin_src="$1"
  local version="$2"
  local out_app="$3"
  local ts_mode="${4:---timestamp}"

  [[ -f "$bin_src" ]] || fail "Source binary not found: $bin_src"
  [[ -x /usr/bin/codesign && -x /usr/bin/security ]] || fail "macOS packaging requires /usr/bin/codesign and /usr/bin/security"

  local ts_flag="--timestamp"
  case "$ts_mode" in
    --timestamp) ts_flag="--timestamp" ;;
    --no-timestamp) ts_flag="--timestamp=none" ;;
    *) fail "Unknown timestamp flag: $ts_mode" ;;
  esac

  local tmp_parent stage_app
  tmp_parent="$(dirname "$out_app")"
  mkdir -p "$tmp_parent"
  stage_app="$(mktemp -d "${tmp_parent}/.CorralHost.build.XXXXXX")/CorralHost.app"
  trap 'rm -rf "$(dirname "$stage_app")"' RETURN

  mkdir -p "${stage_app}/Contents/MacOS"
  cp "$bin_src" "${stage_app}/Contents/MacOS/corral"
  chmod 755 "${stage_app}/Contents/MacOS/corral"

  cat > "${stage_app}/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>Corral</string>
	<key>CFBundleExecutable</key>
	<string>corral</string>
	<key>CFBundleIdentifier</key>
	<string>${BUNDLE_ID}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Corral</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${version}</string>
	<key>CFBundleVersion</key>
	<string>${version}</string>
	<key>LSBackgroundOnly</key>
	<true/>
	<key>LSMinimumSystemVersion</key>
	<string>13.0</string>
	<key>NSBonjourServices</key>
	<array>
		<string>_corral._tcp.</string>
	</array>
	<key>NSLocalNetworkUsageDescription</key>
	<string>Corral uses the local network to connect directly to your phone and local devices without a public relay.</string>
</dict>
</plist>
PLIST

  if [[ "${CORRAL_CLI_SIGN_ADHOC:-0}" == "1" ]]; then
    if [[ -d "$DEFAULT_DEST_APP" ]] && is_developer_id "$(codesign_meta "$DEFAULT_DEST_APP")"; then
      fail "Refusing ad-hoc signing over an installed Developer ID CorralHost.app."
    fi
    echo "Warning: ad-hoc CorralHost.app build; macOS may re-prompt for Local Network access after rebuilds." >&2
    /usr/bin/codesign --force --deep --identifier "$BUNDLE_ID" --sign - "$stage_app"
    /usr/bin/codesign --verify --deep --strict "$stage_app"
  else
    local requested="${CORRAL_CLI_CODESIGN_IDENTITY:-Developer ID Application}"
    local identities matches count
    identities="$(/usr/bin/security find-identity -v -p codesigning 2>/dev/null || true)"
    matches="$(awk -v selection="$requested" '/"Developer ID Application:/ && index($0, selection) {print $2}' <<<"$identities")"
    count="$(grep -c . <<<"$matches" || true)"
    if [[ "$count" -ne 1 ]]; then
      fail "Expected exactly 1 Developer ID Application identity (matched ${count}); set CORRAL_CLI_CODESIGN_IDENTITY."
    fi
    /usr/bin/codesign --force --options runtime "$ts_flag" \
      --identifier "$BUNDLE_ID" --sign "$matches" "$stage_app"
    verify_bundle_dev_id "$stage_app" || fail "Developer ID verification failed for CorralHost.app."
  fi

  rm -rf "$out_app"
  mv "$stage_app" "$out_app"
}

cmd_install() {
  [[ $# -ge 1 && $# -le 2 ]] || fail "Usage: package-macos-host-app.sh install <src_app_path> [dest_app_path]"
  local src_app="$1"
  local dest_app="${2:-$DEFAULT_DEST_APP}"

  [[ -d "$src_app" && -f "${src_app}/Contents/MacOS/corral" ]] || fail "Invalid CorralHost.app source: $src_app"

  local meta id
  meta="$(codesign_meta "$src_app")"
  id="$(codesign_id "$meta")"
  if is_developer_id "$meta" && [[ "$id" == "$BUNDLE_ID" ]] && verify_bundle_dev_id "$src_app"; then
    check_continuity "$src_app" "$dest_app"
  elif [[ "${CORRAL_CLI_ALLOW_UNSIGNED:-0}" == "1" || "${CORRAL_CLI_SIGN_ADHOC:-0}" == "1" ]]; then
    check_continuity "$src_app" "$dest_app"
    echo "Warning: installing ad-hoc CorralHost.app; macOS may re-prompt for Local Network access." >&2
  else
    fail "CorralHost.app must be Developer ID signed with identifier ${BUNDLE_ID} (got: ${id:-unsigned})."
  fi

  local dest_parent stage_dir stage_app backup_app
  dest_parent="$(dirname "$dest_app")"
  mkdir -p "$dest_parent"
  stage_dir="$(mktemp -d "${dest_parent}/.CorralHost.stage.XXXXXX")"
  stage_app="${stage_dir}/CorralHost.app"
  backup_app="${dest_parent}/.CorralHost.prev.$$"
  trap 'rm -rf "$stage_dir" "$backup_app"' RETURN

  ditto "$src_app" "$stage_app"
  chmod 755 "${stage_app}/Contents/MacOS/corral"

  rm -rf "$backup_app"
  if [[ -e "$dest_app" ]]; then
    mv "$dest_app" "$backup_app"
  fi
  if ! mv "$stage_app" "$dest_app"; then
    [[ -e "$backup_app" ]] && mv "$backup_app" "$dest_app" || true
    fail "Failed to move staged CorralHost.app into ${dest_app}"
  fi
  rm -rf "$backup_app"

  if [[ -x "$LSREGISTER" ]]; then
    "$LSREGISTER" -f "$dest_app" >/dev/null 2>&1 || true
  fi
}

subcmd="${1:-}"
shift || true
case "$subcmd" in
  build) cmd_build "$@" ;;
  install) cmd_install "$@" ;;
  *) fail "Usage: package-macos-host-app.sh <build|install> ..." ;;
esac
