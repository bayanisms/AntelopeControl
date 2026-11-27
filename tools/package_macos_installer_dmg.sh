#!/usr/bin/env bash
# Build the macOS installer disk image: the app, the guided installer
# ("Install AntelopeControl.command"), a short how-to and an Applications
# shortcut for drag installs.
#
# The app is sealed ad hoc (no Developer ID, no notarization), exactly as
# tools/package_unsigned_dmg.sh does. Run `cargo tauri build --bundles app`
# first so target/release/bundle/macos/AntelopeControl.app exists.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_DIR="$ROOT/target/release/bundle/macos"
APP="$APP_DIR/AntelopeControl.app"
INSTALLER_DIR="$ROOT/installer/macos"
INSTALLER="$INSTALLER_DIR/Install AntelopeControl.command"
HOWTO="$INSTALLER_DIR/How to install.txt"
PACKAGE_ARCH="$(uname -m)"
if [[ "$PACKAGE_ARCH" == arm64 ]]; then PACKAGE_ARCH=aarch64; fi
DEFAULT_OUTPUT="$ROOT/target/release/bundle/dmg/AntelopeControl_0.1.0_${PACKAGE_ARCH}_installer.dmg"

if [[ $# -eq 0 ]]; then
  OUTPUT="$DEFAULT_OUTPUT"
elif [[ $# -eq 1 ]]; then
  if [[ -z "$1" ]]; then
    echo "output path is empty (explicit empty argument is rejected; omit the argument to use the default)" >&2
    exit 1
  fi
  OUTPUT="$1"
else
  echo "expected at most one output path, got $#" >&2
  exit 1
fi

if [[ "$OUTPUT" != *.dmg ]]; then
  echo "output path must end in .dmg: $OUTPUT" >&2
  exit 1
fi
if [[ "$OUTPUT" == "/" ]]; then
  echo "output path must not be the filesystem root" >&2
  exit 1
fi
if [[ -d "$OUTPUT" ]]; then
  echo "output path is a directory: $OUTPUT" >&2
  exit 1
fi

ROOT_REAL="$(cd "$ROOT" && pwd -P)"
OUTPUT_PARENT="$(dirname "$OUTPUT")"
mkdir -p "$OUTPUT_PARENT"
PARENT_REAL="$(cd "$OUTPUT_PARENT" && pwd -P)"
case "$PARENT_REAL" in
  "$ROOT_REAL"|"$ROOT_REAL"/*) ;;
  *)
    echo "output path must be inside the repository: $OUTPUT" >&2
    exit 1
    ;;
esac

if [[ ! -d "$APP" ]]; then
  echo "missing release app bundle; run cargo tauri build --bundles app first" >&2
  exit 1
fi
for required in "$INSTALLER" "$HOWTO"; do
  if [[ ! -f "$required" ]]; then
    echo "missing installer file: $required" >&2
    exit 1
  fi
done
if ! command -v codesign >/dev/null 2>&1; then
  echo "codesign is not available; cannot seal or verify the app" >&2
  exit 1
fi
if [[ -e "$OUTPUT" ]] && codesign --verify --strict "$OUTPUT" >/dev/null 2>&1; then
  echo "refusing to overwrite a signed DMG: $OUTPUT" >&2
  exit 1
fi

# The installer has to run under the bash that ships with macOS (3.2).
/bin/bash -n "$INSTALLER"

# A local build records the build machine's paths (and so the builder's user
# name) in the binaries unless they were remapped. Check every file in the
# bundle for this machine's home directory and refuse to package a build that
# has it. ALLOW_BUILD_PATHS=1 turns that into a warning for a build that will
# never leave this machine.
leaks=0
while IFS= read -r -d '' file; do
  if LC_ALL=C grep -a -q -F -e "$HOME/" -e "/Users/$(id -un)/" -e "/home/$(id -un)/" "$file"; then
    echo "build-machine path in: ${file#"$APP"/}" >&2
    leaks=$((leaks + 1))
  fi
done < <(find "$APP" -type f -print0)
if [[ "$leaks" != 0 ]]; then
  if [[ "${ALLOW_BUILD_PATHS:-0}" == 1 ]]; then
    echo "warning: $leaks file(s) contain build-machine paths (ALLOW_BUILD_PATHS=1)" >&2
  else
    echo "error: $leaks file(s) contain build-machine paths; rebuild with path remapping" >&2
    echo "       (or set ALLOW_BUILD_PATHS=1 for a build you will not share)" >&2
    exit 1
  fi
fi

python3 "$ROOT/tools/seal_local_macos_bundle.py" --app "$APP"

STAGING="$(mktemp -d "$ROOT/target/dmg-stage.XXXXXX")"
trap 'rm -rf -- "$STAGING"' EXIT

cp -pR "$APP" "$STAGING/AntelopeControl.app"
codesign --verify --deep --strict "$STAGING/AntelopeControl.app"
cp "$INSTALLER" "$STAGING/Install AntelopeControl.command"
chmod 755 "$STAGING/Install AntelopeControl.command"
cp "$HOWTO" "$STAGING/How to install.txt"
chmod 644 "$STAGING/How to install.txt"
ln -s /Applications "$STAGING/Applications"
# Nothing staged should carry attributes from the build machine.
xattr -cr "$STAGING/Install AntelopeControl.command" "$STAGING/How to install.txt" 2>/dev/null || true

rm -f -- "$OUTPUT"
hdiutil create -srcfolder "$STAGING" -volname AntelopeControl -fs APFS -format UDZO "$OUTPUT"

if [[ ! -f "$OUTPUT" ]]; then
  echo "hdiutil did not produce $OUTPUT" >&2
  exit 1
fi
file "$OUTPUT"
