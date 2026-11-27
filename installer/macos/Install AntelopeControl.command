#!/bin/bash
# AntelopeControl installer for macOS.
#
# Copies AntelopeControl.app into the Applications folder, checks that this Mac
# can run it, looks for the audio interface on USB, and warns when the stock
# control software is holding the interface. Nothing here needs sudo and no
# driver, kernel extension or system rule is installed: macOS lets a user
# program talk to the interface's control endpoint directly.
#
# Run it by double-clicking, or from Terminal:
#   bash "/Volumes/AntelopeControl/Install AntelopeControl.command" --help
#
# Written for the /bin/bash 3.2 that ships with macOS.

if [ -z "${BASH_VERSION:-}" ]; then exec /bin/bash "$0" "$@"; fi
set -u

APP_NAME="AntelopeControl"
APP_BUNDLE="AntelopeControl.app"
APP_EXECUTABLE="ac-ui"
BUNDLE_ID="com.antelopecontrol.discrete4"
DEVICE_LABEL="Discrete 4"
USB_VENDOR_HEX="23e5"
USB_PRODUCT_HEX="a270"
USB_VENDOR_DEC=9189    # 0x23e5, the form ioreg prints
USB_PRODUCT_DEC=41584  # 0xa270
FALLBACK_MIN_MACOS="14.0"
WAIT_SECONDS=120

PATH="/usr/bin:/bin:/usr/sbin:/sbin"
export PATH

MODE="install"
ASSUME_YES=0
CLEAR_QUARANTINE=0
NO_OPEN=0
DEST_DIR=""
DEST_GIVEN=0
APP_SOURCE=""
STAGED=""
ASIDE=""
ASIDE_TARGET=""
SWAPPED=0

INTERACTIVE=0
if [ -t 0 ] && [ -t 1 ]; then INTERACTIVE=1; fi

if [ -t 1 ]; then
  C_BOLD=$'\033[1m'; C_RED=$'\033[31m'; C_GREEN=$'\033[32m'
  C_YELLOW=$'\033[33m'; C_OFF=$'\033[0m'
else
  C_BOLD=""; C_RED=""; C_GREEN=""; C_YELLOW=""; C_OFF=""
fi

step() { printf '\n%s== %s%s\n' "$C_BOLD" "$1" "$C_OFF"; }
ok()   { printf '  %s[ ok ]%s %s\n' "$C_GREEN" "$C_OFF" "$1"; }
warn() { printf '  %s[warn]%s %s\n' "$C_YELLOW" "$C_OFF" "$1"; }
bad()  { printf '  %s[fail]%s %s\n' "$C_RED" "$C_OFF" "$1"; }
note() { printf '         %s\n' "$1"; }
die()  { bad "$1"; shift; for line in "$@"; do note "$line"; done; exit 1; }

# ask "question" default(y|n) -> 0 for yes. Without a terminal the answer is
# no, so a piped or scripted run never changes anything it was not told to.
ask() {
  local question="$1" default="${2:-n}" hint reply
  if [ "$ASSUME_YES" = 1 ]; then return 0; fi
  if [ "$INTERACTIVE" != 1 ]; then return 1; fi
  if [ "$default" = y ]; then hint="[Y/n]"; else hint="[y/N]"; fi
  printf '  %s %s ' "$question" "$hint"
  IFS= read -r reply || reply=""
  case "$reply" in
    [yY]|[yY][eE][sS]) return 0 ;;
    "") if [ "$default" = y ]; then return 0; else return 1; fi ;;
    *) return 1 ;;
  esac
}

usage() {
  cat <<EOF
$APP_NAME installer for macOS

Usage: bash "$(basename "$0")" [options]

  (no options)        install the app, then look for the interface
  --detect            only look for the interface; change nothing
  --uninstall         remove the app (your sessions and settings are kept)
  --yes, -y           answer yes to the ordinary questions (replace an older
                      copy, open the app, remove it). Does not cover
                      --clear-quarantine.
  --clear-quarantine  remove the download quarantine mark from the installed
                      copy without asking. Read the note the installer prints
                      about what that means before using it.
  --dest DIR          install into DIR instead of the Applications folder
  --app PATH          install this $APP_BUNDLE instead of the one next to
                      the installer
  --no-open           do not offer to open the app at the end
  --help, -h          show this help

Exit status: 0 done, 1 a step failed, 2 unknown option, and for --detect
1 also means the interface was not found.
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --detect) MODE="detect" ;;
    --uninstall) MODE="uninstall" ;;
    --yes|-y) ASSUME_YES=1 ;;
    --clear-quarantine) CLEAR_QUARANTINE=1 ;;
    --no-open) NO_OPEN=1 ;;
    --dest)
      if [ $# -lt 2 ] || [ -z "$2" ]; then bad "--dest needs a folder"; exit 2; fi
      DEST_DIR="$2"; DEST_GIVEN=1; shift ;;
    --app)
      if [ $# -lt 2 ] || [ -z "$2" ]; then bad "--app needs a path"; exit 2; fi
      APP_SOURCE="$2"; shift ;;
    --help|-h) usage; exit 0 ;;
    *) bad "unknown option: $1"; usage >&2; exit 2 ;;
  esac
  shift
done

cleanup() {
  # An interrupted swap: the previous copy was moved aside and the new one
  # never arrived. Put the previous copy back before anything else.
  if [ -n "$ASIDE" ] && [ -e "$ASIDE" ]; then
    if [ -n "$ASIDE_TARGET" ] && [ ! -e "$ASIDE_TARGET" ]; then
      if mv -- "$ASIDE" "$ASIDE_TARGET" 2>/dev/null; then
        warn "Interrupted: the previous copy was put back at $ASIDE_TARGET"
      else
        warn "Interrupted: the previous copy is at $ASIDE"
      fi
    elif [ -n "$ASIDE_TARGET" ] && [ "$SWAPPED" = 1 ]; then
      rm -rf -- "$ASIDE"
    fi
  fi
  # Otherwise only ever removes the installer's own half-written copy.
  if [ -n "$STAGED" ] && [ -e "$STAGED" ]; then rm -rf -- "$STAGED"; fi
}
trap cleanup EXIT
# Ctrl-C or a closed Terminal window still goes through cleanup.
trap 'exit 130' INT
trap 'exit 129' HUP
trap 'exit 143' TERM

# --- small helpers -----------------------------------------------------------

# version_ge A B -> 0 when dotted version A is at least B.
version_ge() {
  local a1 a2 a3 b1 b2 b3
  IFS=. read -r a1 a2 a3 <<EOF
$1
EOF
  IFS=. read -r b1 b2 b3 <<EOF
$2
EOF
  a1="${a1%%[!0-9]*}"; a2="${a2%%[!0-9]*}"; a3="${a3%%[!0-9]*}"
  b1="${b1%%[!0-9]*}"; b2="${b2%%[!0-9]*}"; b3="${b3%%[!0-9]*}"
  a1="${a1:-0}"; a2="${a2:-0}"; a3="${a3:-0}"
  b1="${b1:-0}"; b2="${b2:-0}"; b3="${b3:-0}"
  if [ "$a1" -ne "$b1" ]; then [ "$a1" -gt "$b1" ]; return; fi
  if [ "$a2" -ne "$b2" ]; then [ "$a2" -gt "$b2" ]; return; fi
  [ "$a3" -ge "$b3" ]
}

plist_value() { # plist_value FILE KEY
  /usr/libexec/PlistBuddy -c "Print :$2" "$1" 2>/dev/null
}

# Full executable paths of every running process, one per line.
running_executables() { ps -axo comm= 2>/dev/null; }

app_is_running() { # app_is_running /path/to/AntelopeControl.app
  running_executables | grep -Fxq -- "$1/Contents/MacOS/$APP_EXECUTABLE"
}

# Names of running stock control processes that own the control endpoint.
stock_control_running() {
  running_executables | awk -F/ '
    $NF == "ManagerServer" || $NF == "AntelopeAudioServer" { seen[$NF] = 1 }
    END { for (name in seen) print name }'
}

# Prints the USB product name of the interface and returns 0 when it is
# attached. Reads the USB registry only; the serial number is never read out.
usb_scan() {
  ioreg -p IOUSB -l -w0 2>/dev/null | awk -v vid="$USB_VENDOR_DEC" -v pid="$USB_PRODUCT_DEC" '
    function flush() {
      if (v == vid && p == pid && !found) {
        found = 1
        print (name != "" ? name : "USB device")
      }
    }
    /^[ |]*\+-o / {
      flush(); v = ""; p = ""
      name = $0
      sub(/^[ |]*\+-o /, "", name); sub(/@.*/, "", name); sub(/ *<.*/, "", name)
      next
    }
    /"idVendor" = /  { x = $0; sub(/.*"idVendor" = /, "", x);  v = x + 0 }
    /"idProduct" = / { x = $0; sub(/.*"idProduct" = /, "", x); p = x + 0 }
    END { flush(); exit(found ? 0 : 1) }'
}

wait_for_device() {
  local waited=0 key=""
  if [ "$INTERACTIVE" != 1 ] || [ "$ASSUME_YES" = 1 ]; then return 1; fi
  note "Connect the $DEVICE_LABEL with a USB cable and switch it on."
  note "Waiting up to $((WAIT_SECONDS / 60)) minutes. Press S to skip."
  printf '         '
  while [ "$waited" -lt "$WAIT_SECONDS" ]; do
    if DEVICE_NAME="$(usb_scan)"; then printf '\n'; return 0; fi
    key=""
    IFS= read -r -s -n 1 -t 1 key || true
    case "$key" in s|S) printf '\n'; return 1 ;; esac
    waited=$((waited + 1))
    if [ $((waited % 5)) -eq 0 ]; then printf '.'; fi
  done
  printf '\n'
  return 1
}

# --- steps -------------------------------------------------------------------

DEVICE_NAME=""

check_device() { # 0 attached, 1 not attached
  step "Looking for the $DEVICE_LABEL"
  if ! command -v ioreg >/dev/null 2>&1; then
    warn "ioreg is not available, so the USB bus could not be read"
    return 1
  fi
  if DEVICE_NAME="$(usb_scan)" || wait_for_device; then
    ok "$DEVICE_LABEL found on USB (it reports itself as \"$DEVICE_NAME\")"
    note "USB id $USB_VENDOR_HEX:$USB_PRODUCT_HEX. macOS needs no driver or rule for it."
    return 0
  fi
  warn "No $DEVICE_LABEL on USB (looked for id $USB_VENDOR_HEX:$USB_PRODUCT_HEX)"
  note "Things to check:"
  note " - the interface is switched on"
  note " - it is connected to the USB port, not only Thunderbolt:"
  note "   $APP_NAME controls the interface over USB"
  note " - the cable carries data (some USB-C cables only charge)"
  note " - try a port on the Mac itself instead of a hub or dock"
  note "Check again at any time with:"
  note "   bash \"$0\" --detect"
  note "   (the installer disk image has to be open for that command)"
  return 1
}

check_stock_control() {
  local names
  names="$(stock_control_running | tr '\n' ' ')"
  names="${names% }"
  if [ -z "$names" ]; then
    ok "The stock control software is not holding the interface"
    return 0
  fi
  warn "The stock control software is running ($names)"
  note "Only one program can own the interface's control endpoint. Quit the"
  note "stock control panel and its launcher before you open $APP_NAME."
  note "The installer does not stop it for you."
  return 1
}

check_system() {
  local app="$1" os_version min_version kinds machine
  step "Checking this Mac"
  if [ "$(uname -s)" != "Darwin" ]; then
    die "This installer is for macOS." "On Linux use the .run installer instead."
  fi
  os_version="$(sw_vers -productVersion 2>/dev/null)"
  min_version="$(plist_value "$app/Contents/Info.plist" LSMinimumSystemVersion)"
  if [ -z "$min_version" ]; then min_version="$FALLBACK_MIN_MACOS"; fi
  if [ -z "$os_version" ]; then
    warn "Could not read the macOS version; $APP_NAME needs $min_version or later"
  elif version_ge "$os_version" "$min_version"; then
    ok "macOS $os_version (needs $min_version or later)"
  else
    die "macOS $os_version is too old; $APP_NAME needs $min_version or later."
  fi

  if [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then
    machine="arm64"
  else
    machine="x86_64"
  fi
  kinds="$(file -b "$app/Contents/MacOS/$APP_EXECUTABLE" 2>/dev/null)"
  case "$kinds" in
    *"$machine"*) ok "The app is built for this Mac's processor ($machine)" ;;
    "") warn "Could not read the app's processor type" ;;
    *)
      if [ "$machine" = "x86_64" ]; then
        die "This build is for Apple silicon Macs; this Mac has an Intel processor." \
            "Build from source on this Mac instead (see the README)."
      fi
      die "This build does not match this Mac's processor ($machine)."
      ;;
  esac
}

find_source_app() {
  local here
  if [ -n "$APP_SOURCE" ]; then
    APP_SOURCE="${APP_SOURCE%/}"
  else
    here="$(cd "$(dirname "$0")" 2>/dev/null && pwd -P)"
    APP_SOURCE="$here/$APP_BUNDLE"
  fi
  if [ ! -d "$APP_SOURCE" ] || [ ! -f "$APP_SOURCE/Contents/Info.plist" ] \
     || [ ! -x "$APP_SOURCE/Contents/MacOS/$APP_EXECUTABLE" ]; then
    die "Could not find $APP_BUNDLE at $APP_SOURCE" \
        "Run the installer from the opened disk image, or pass --app PATH."
  fi
  if [ "$(plist_value "$APP_SOURCE/Contents/Info.plist" CFBundleIdentifier)" != "$BUNDLE_ID" ]; then
    die "$APP_SOURCE is not $APP_NAME (unexpected bundle identifier)."
  fi
}

verify_bundle() { # verify_bundle PATH LABEL
  if ! command -v codesign >/dev/null 2>&1; then
    warn "codesign is not available, so $2 could not be checked for damage"
    return 0
  fi
  if codesign --verify --deep --strict "$1" >/dev/null 2>&1; then
    ok "$2 is intact (its code seal verifies)"
    return 0
  fi
  return 1
}

choose_destination() {
  if [ -n "$DEST_DIR" ]; then
    DEST_DIR="${DEST_DIR%/}"
    if [ -z "$DEST_DIR" ]; then die "--dest must not be the filesystem root."; fi
    if [ ! -d "$DEST_DIR" ]; then die "--dest folder does not exist: $DEST_DIR"; fi
  elif [ -d /Applications ] && [ -w /Applications ]; then
    DEST_DIR="/Applications"
  else
    DEST_DIR="$HOME/Applications"
    if ! mkdir -p "$DEST_DIR" 2>/dev/null; then
      die "Could not create $DEST_DIR"
    fi
    note "This account cannot write to /Applications, so the app goes into"
    note "$DEST_DIR (no administrator password needed)."
  fi
  if [ ! -w "$DEST_DIR" ]; then die "Cannot write to $DEST_DIR"; fi
}

install_app() {
  local target="$DEST_DIR/$APP_BUNDLE" version old_version
  step "Installing $APP_NAME"
  version="$(plist_value "$APP_SOURCE/Contents/Info.plist" CFBundleShortVersionString)"

  if [ "$APP_SOURCE" -ef "$target" ]; then
    ok "$APP_NAME ${version:-} is already in $DEST_DIR"
    return 0
  fi

  if ! verify_bundle "$APP_SOURCE" "The app in the installer"; then
    die "The app in the installer is damaged (its code seal does not verify)." \
        "Download the disk image again."
  fi
  note "The seal shows the app is complete and unmodified since it was built."
  note "It is not an Apple notarization and does not say who built it."

  if [ -e "$target" ]; then
    # Same rule as the uninstaller: never replace something that is not this app.
    if [ "$(plist_value "$target/Contents/Info.plist" CFBundleIdentifier)" != "$BUNDLE_ID" ]; then
      die "$target exists but is not $APP_NAME (unexpected bundle identifier)." \
          "Nothing was changed. Move or rename it, or install elsewhere with --dest."
    fi
    old_version="$(plist_value "$target/Contents/Info.plist" CFBundleShortVersionString)"
    if app_is_running "$target"; then
      die "$APP_NAME is running from $target" \
          "Quit it (AntelopeControl menu > Quit), then run the installer again."
    fi
    note "$target already exists (version ${old_version:-unknown})."
    if ! ask "Replace it with version ${version:-unknown}?" y; then
      die "Left the existing copy alone." \
          "Run again and answer yes, or pass --yes, to replace it."
    fi
  fi

  # Copy next to the final place first, check the copy, then swap it in, so an
  # interrupted or failed copy never leaves a half-written app behind.
  STAGED="$DEST_DIR/.$APP_BUNDLE.installing.$$"
  if [ -e "$STAGED" ]; then rm -rf -- "$STAGED"; fi
  if ! ditto "$APP_SOURCE" "$STAGED"; then
    die "Copying the app into $DEST_DIR failed."
  fi
  if command -v codesign >/dev/null 2>&1 \
     && ! codesign --verify --deep --strict "$STAGED" >/dev/null 2>&1; then
    die "The copied app did not verify; nothing was changed in $DEST_DIR."
  fi

  if [ -e "$target" ]; then
    # Set before the move so an interruption at any point restores it.
    ASIDE_TARGET="$target"
    ASIDE="$DEST_DIR/.$APP_BUNDLE.replaced.$$"
    if ! mv -- "$target" "$ASIDE"; then
      ASIDE=""
      die "Could not move the existing copy out of the way; nothing was changed."
    fi
  fi
  if ! mv -- "$STAGED" "$target"; then
    if [ -n "$ASIDE" ]; then
      if mv -- "$ASIDE" "$target" 2>/dev/null; then
        ASIDE=""
        die "Could not put the app in place; the previous copy was put back."
      fi
      die "Could not put the app in place." "The previous copy is at $ASIDE"
    fi
    die "Could not put the app in place."
  fi
  SWAPPED=1
  STAGED=""
  if [ -n "$ASIDE" ]; then
    rm -rf -- "$ASIDE" || warn "Could not remove the replaced copy at $ASIDE"
    ASIDE=""
  fi
  ok "Installed $APP_NAME ${version:-} to $target"
}

report_dependencies() {
  step "Dependencies and permissions"
  ok "Nothing else to install"
  note "The app uses the web view built into macOS and carries its own"
  note "background service, which it starts and stops itself. It installs no"
  note "driver, no kernel or system extension, no launch agent and needs no"
  note "administrator password. Audio keeps using whatever driver you have."
}

handle_quarantine() {
  local target="$DEST_DIR/$APP_BUNDLE"
  step "Gatekeeper"
  if ! xattr -p com.apple.quarantine "$target" >/dev/null 2>&1; then
    ok "The installed copy carries no download quarantine mark"
    return 0
  fi
  QUARANTINED=1
  warn "The installed copy carries the macOS download quarantine mark"
  note "$APP_NAME is not signed with an Apple Developer ID and is not"
  note "notarized, so macOS will refuse to open a quarantined copy at first."
  note "Two ways forward:"
  note " 1. Try to open the app once, then go to System Settings > Privacy &"
  note "    Security, find the message about $APP_NAME and choose Open Anyway."
  note " 2. Let this installer remove the mark from the installed copy only:"
  note "      xattr -dr com.apple.quarantine \"$target\""
  note "    That skips Gatekeeper's check for this app. Only do it if you"
  note "    trust where you got this disk image."
  local go=1
  if [ "$CLEAR_QUARANTINE" = 1 ]; then
    go=0
  elif [ "$INTERACTIVE" = 1 ]; then
    printf '  Remove the quarantine mark now? [y/N] '
    local reply=""
    IFS= read -r reply || reply=""
    case "$reply" in [yY]|[yY][eE][sS]) go=0 ;; esac
  fi
  if [ "$go" != 0 ]; then
    note "Left the mark in place. Use way 1 above when you first open the app."
    return 0
  fi
  if xattr -dr com.apple.quarantine "$target" 2>/dev/null \
     && ! xattr -p com.apple.quarantine "$target" >/dev/null 2>&1; then
    QUARANTINED=0
    ok "Removed the quarantine mark from $target"
  else
    warn "Could not remove the quarantine mark; use way 1 above"
  fi
}

QUARANTINED=0

do_detect() {
  local rc=0
  check_device || rc=1
  check_stock_control || true
  exit "$rc"
}

# uninstall_one DIR -> 0 when DIR held a copy (removed or not), 1 when it did not
uninstall_one() {
  local target="$1/$APP_BUNDLE"
  [ -d "$target" ] || return 1
  if [ "$(plist_value "$target/Contents/Info.plist" CFBundleIdentifier)" != "$BUNDLE_ID" ]; then
    warn "$target is not $APP_NAME (unexpected bundle identifier); left alone"
    return 0
  fi
  if app_is_running "$target"; then
    die "$APP_NAME is running from $target" "Quit it, then run --uninstall again."
  fi
  if ! ask "Remove $target?" n; then
    note "Left $target in place (answer y, or pass --yes, to remove it)."
    return 0
  fi
  if rm -rf -- "$target"; then
    ok "Removed $target"
  else
    bad "Could not remove $target"
    UNINSTALL_FAILED=1
  fi
  return 0
}

do_uninstall() {
  local found=0
  UNINSTALL_FAILED=0
  step "Removing $APP_NAME"
  if [ -n "$DEST_DIR" ]; then
    if uninstall_one "${DEST_DIR%/}"; then found=1; fi
  else
    if uninstall_one "/Applications"; then found=1; fi
    if uninstall_one "$HOME/Applications"; then found=1; fi
  fi
  if [ "$found" = 0 ]; then
    ok "No installed copy of $APP_NAME found"
  fi
  note "Your sessions and settings were kept in:"
  note "  $HOME/Library/Application Support/$BUNDLE_ID"
  note "Delete that folder yourself if you want them gone too."
  exit "$UNINSTALL_FAILED"
}

setup_cabinet_models() {
  local helper="$DEST_DIR/$APP_BUNDLE/Contents/MacOS/anteloped-sidecar"
  step "Cabinet models (optional)"
  if "$helper" --cabinet-data-status >/dev/null 2>&1; then
    ok "Found compatible model data on this computer"
    return 0
  fi
  note "All other controls work without this optional data."
  note "Download the 327 MiB panel package directly from Antelope and keep only"
  note "its cabinet response data. No factory app runs; no login or device ID is sent."
  if ask "Download cabinet models from Antelope now?" n; then
    if "$helper" --download-cabinet-data; then
      ok "Cabinet model data installed for your user account"
    else
      warn "Cabinet data could not be downloaded. The app is still ready to use."
      note "Try again later in Settings > Cabinet models."
    fi
  else
    note "Skipped. You can download or import it later in Settings > Cabinet models."
  fi
}

do_install() {
  local target device_rc=0 stock_rc=0
  printf '%s%s installer%s\n' "$C_BOLD" "$APP_NAME" "$C_OFF"
  find_source_app
  check_system "$APP_SOURCE"
  choose_destination
  install_app
  target="$DEST_DIR/$APP_BUNDLE"
  report_dependencies
  handle_quarantine
  check_device || device_rc=1
  check_stock_control || stock_rc=1
  setup_cabinet_models

  step "Done"
  ok "$APP_NAME is installed at $target"
  if [ "$device_rc" != 0 ]; then
    warn "The interface was not found; the app will show DEVICE NOT FOUND until it is"
  fi
  if [ "$stock_rc" != 0 ]; then
    warn "Quit the stock control software before opening $APP_NAME"
  fi
  if [ "$QUARANTINED" = 1 ]; then
    note "First launch: macOS will block the app once. Allow it under"
    note "System Settings > Privacy & Security > Open Anyway."
  fi
  if [ "$DEST_GIVEN" = 1 ]; then
    note "Remove it later with:  bash \"$0\" --uninstall --dest \"$DEST_DIR\""
  else
    note "Remove it later with:  bash \"$0\" --uninstall"
  fi
  note "(that command needs the installer disk image open; or simply drag"
  note "$APP_BUNDLE to the Trash)."

  if [ "$NO_OPEN" = 1 ]; then exit 0; fi
  if [ "$stock_rc" != 0 ]; then
    note "Not opening the app now because the stock control software is running."
    exit 0
  fi
  if ask "Open $APP_NAME now?" y; then
    open "$target" || warn "Could not open $target"
  fi
  exit 0
}

case "$MODE" in
  detect) do_detect ;;
  uninstall) do_uninstall ;;
  *) do_install ;;
esac
