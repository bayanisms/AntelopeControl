#!/usr/bin/env bash
# Native build on macOS or Linux; no Antelope software or data is needed.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
if [[ "$(uname -s)" == Darwin ]]; then
  export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.0}"
fi
if [[ -n "${AC_MACOS_LINKER:-}" ]]; then
  export RUSTC_WRAPPER="$ROOT/tools/rustc_with_linker.sh"
fi
# Remap compiler diagnostics/panic paths before creating distributable binaries.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build --remap-path-prefix=$ROOT=/src/AntelopeControl"
python3 tools/prepare_tauri_sidecar.py
cargo build --locked --release -p anteloped -p acctl
case "$(uname -s)" in
  Darwin)
    (cd crates/ac-ui && cargo tauri build --bundles app)
    bash tools/package_macos_installer_dmg.sh
    ;;
  Linux)
    (cd crates/ac-ui && APPIMAGE_EXTRACT_AND_RUN=1 NO_STRIP=true cargo tauri build --bundles appimage)
    ;;
  *) echo "Build on macOS or Linux." >&2; exit 1 ;;
esac
