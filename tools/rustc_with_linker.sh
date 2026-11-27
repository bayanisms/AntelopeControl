#!/usr/bin/env bash
# Optional local macOS workaround; also applies to host procedural macros.
set -euo pipefail
: "${AC_MACOS_LINKER:?Set AC_MACOS_LINKER to an installed ld64.lld executable}"
[[ -x "$AC_MACOS_LINKER" ]] || { echo "Linker is not executable: $AC_MACOS_LINKER" >&2; exit 1; }
compiler="$1"
shift
# Tauri's deployment minimum applies to the shipped app. Propagating it to
# build-machine proc-macro dylibs triggers a loader bug on newer local SDKs.
for arg in "$@"; do
  case "$arg" in
    proc-macro|--crate-type=proc-macro) unset MACOSX_DEPLOYMENT_TARGET ;;
  esac
done
exec "$compiler" "$@" -C "link-arg=-fuse-ld=$AC_MACOS_LINKER"
