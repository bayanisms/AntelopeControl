#!/usr/bin/env bash
# Unsigned local DMG packaging helper for AntelopeControl.
#
# Usage:
#   tools/package_unsigned_dmg.sh            # writes to the default target path
#   tools/package_unsigned_dmg.sh OUT.dmg    # writes to OUT.dmg
#
# Fail-closed rules (in order):
#   * zero arguments        -> default destination inside the project root
#   * one empty argument    -> rejected (explicit empty is NOT "use default")
#   * more than one argument-> rejected
#   * not a .dmg path       -> rejected
#   * destination is '/'    -> rejected
#   * destination is a dir  -> rejected
#   * destination parent, resolved physically (symlinks followed), is not
#     under the canonical project root -> rejected
#   * missing app bundle -> rejected
#   * destination exists and codesign --verify --strict accepts it -> refused
#     BEFORE any deletion (we never clobber a verifiably signed artifact on
#     the unsigned path)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_DIR="$ROOT/target/release/bundle/macos"
PACKAGE_ARCH="$(uname -m)"
if [[ "$PACKAGE_ARCH" == arm64 ]]; then PACKAGE_ARCH=aarch64; fi
DEFAULT_OUTPUT="$ROOT/target/release/bundle/dmg/AntelopeControl_0.1.0_${PACKAGE_ARCH}.dmg"

# --- argument handling: distinguish zero args from an explicit empty arg ----
if [[ $# -eq 0 ]]; then
  OUTPUT="$DEFAULT_OUTPUT"
elif [[ $# -eq 1 ]]; then
  if [[ -z "$1" ]]; then
    printf '%s\n' 'output path is empty (explicit empty argument is rejected; omit the argument to use the default)' >&2
    exit 1
  fi
  OUTPUT="$1"
else
  printf '%s\n' "expected at most one output path, got $#" >&2
  exit 1
fi

# --- fail-closed input validation -------------------------------------------
if [[ "$OUTPUT" != *.dmg ]]; then
  printf '%s\n' "output path must end in .dmg (got: $OUTPUT)" >&2
  exit 1
fi

if [[ "$OUTPUT" == '/' || "${OUTPUT%/}" == '' ]]; then
  printf '%s\n' 'output path resolves to the filesystem root' >&2
  exit 1
fi

if [[ -d "$OUTPUT" ]]; then
  printf '%s\n' "output path is a directory: $OUTPUT" >&2
  exit 1
fi

# Canonicalized containment: resolve the destination parent physically so a
# `..` chain or an intermediate symlink cannot escape the project root.
# Component-boundary test: the parent may EQUAL the root or be UNDER it, but
# never be a sibling/prefix trick (a plain "$ROOT"/* string prefix would also
# wrongly reject a destination living directly in the project root).
ROOT_REAL="$(cd "$ROOT" && pwd -P)"
if ! PARENT_REAL="$(cd "$(dirname -- "$OUTPUT")" 2>/dev/null && pwd -P)"; then
  printf '%s\n' "output path's parent does not resolve to an existing directory: $(dirname -- "$OUTPUT")" >&2
  exit 1
fi
case "$PARENT_REAL" in
  "$ROOT_REAL"|"$ROOT_REAL"/*) ;;
  *)
    printf '%s\n' "output path's parent '$PARENT_REAL' is not under (or equal to) the canonical project root '$ROOT_REAL'" >&2
    exit 1
    ;;
esac

# --- fail-closed prerequisites ----------------------------------------------
if [[ ! -d "$APP_DIR/AntelopeControl.app" ]]; then
  printf '%s\n' 'missing release app bundle; run cargo tauri build --bundles app first' >&2
  exit 1
fi

# --- signed-destination guard (BEFORE deletion) -----------------------------
# If the destination already carries a verifiable signature and we are on the
# UNSIGNED packaging path, refuse to clobber it. A single strict verification
# check is used so a legitimate unsigned target is never falsely refused.
if [[ -e "$OUTPUT" ]]; then
  if ! command -v codesign >/dev/null 2>&1; then
    printf '%s\n' "output exists ($OUTPUT) but codesign is unavailable to verify it; delete it or provide codesign" >&2
    exit 1
  fi
  if codesign --verify --strict "$OUTPUT" >/dev/null 2>&1; then
    printf '%s\n' "refusing to overwrite a signed DMG at $OUTPUT; pass a different output path or delete it first" >&2
    exit 1
  fi
fi

# Seal this local app and its known helpers without recursively re-signing the
# byte-pinned vendor cabinet library. The disk image itself remains unsigned.
python3 "$ROOT/tools/seal_local_macos_bundle.py" --app "$APP_DIR/AntelopeControl.app"

# The build directory can retain old writable disk images. Give the bundler a
# new source containing only this app, and remove staging on success or failure.
# Never package build-directory siblings.
STAGING="$(mktemp -d "$ROOT/target/dmg-stage.XXXXXX")"
trap 'rm -rf -- "$STAGING"' EXIT
cp -pR "$APP_DIR/AntelopeControl.app" "$STAGING/AntelopeControl.app"
codesign --verify --deep --strict "$STAGING/AntelopeControl.app"

rm -f -- "$OUTPUT"
# The generated helper's sandbox-safe makehybrid path introduces FinderInfo
# on signed executables. Create a plain APFS image directly: no Finder scripts,
# cosmetic changes or generated-helper dependency, and no bundle mutation.
hdiutil create -srcfolder "$STAGING" -volname AntelopeControl -fs APFS -format UDZO "$OUTPUT"

if [[ ! -f "$OUTPUT" ]]; then
  printf '%s\n' "DMG was not produced at $OUTPUT" >&2
  exit 1
fi

file "$OUTPUT"
