#!/usr/bin/env python3
"""Stage the anteloped daemon as a Tauri v2 externalBin sidecar artifact.

Tauri expects the input artifact named ``{base}-{target-triple}`` (plus a
platform extension) at the configured path; it strips the triple when placing
the executable next to the app binary (``Contents/MacOS/anteloped``).

This script:
  1. Resolves the target triple (TAURI_ENV_TARGET_TRIPLE > CARGO_BUILD_TARGET
     > TARGET > ``rustc -vV`` fallback).
  2. Builds the daemon in release mode for that triple (honors CARGO_TARGET_DIR).
  3. Stages the binary at ``target/tauri-sidecars/anteloped-{triple}`` with the
     executable bit preserved. Idempotent: re-running replaces the staged copy.

Staging under ``target/`` keeps architecture-specific binaries out of the
governance freeze surface.

Pure seam: :func:`compute_stage_paths` is testable without invoking cargo.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys


def host_triple() -> str:
    """Best-effort host target triple from rustc."""
    try:
        out = subprocess.check_output(
            ["rustc", "-vV"], text=True, stderr=subprocess.DEVNULL
        )
        for line in out.splitlines():
            if line.startswith("host:"):
                return line.split(":", 1)[1].strip()
    except (OSError, subprocess.CalledProcessError):
        pass
    raise RuntimeError("could not determine host target triple via rustc")


def resolve_target_triple(env: dict[str, str]) -> str:
    """Resolve the staging target triple from environment, in priority order."""
    for key in ("TAURI_ENV_TARGET_TRIPLE", "CARGO_BUILD_TARGET", "TARGET"):
        val = env.get(key)
        if val:
            return val
    return host_triple()


def resolve_cargo_target_dir(repo_root: str, env: dict[str, str]) -> str:
    """Resolve the Cargo target directory from CARGO_TARGET_DIR, defaulting to <repo>/target.

    Relative values are normalized against repo_root so callers can pass them
    verbatim from ``os.environ``.
    """
    val = env.get("CARGO_TARGET_DIR")
    if val:
        if os.path.isabs(val):
            return val
        return os.path.normpath(os.path.join(repo_root, val))
    return os.path.join(repo_root, "target")


def compute_stage_paths(repo_root: str, cargo_target_dir: str, triple: str) -> dict[str, str]:
    """Pure path computation seam (testable without invoking cargo).

    Returns source (cargo release artifact), destination (Tauri sidecar input),
    and whether a platform extension applies.

    Tauri's documented lookup prefers ``{base}-{triple}{ext}`` at the configured
    path; some versions fall back to the plain base name. We therefore plan to
    stage BOTH forms so the bundled result is independent of Tauri version.

    The staging destination is ALWAYS under ``<repo_root>/target/tauri-sidecars/``
    because that is what ``tauri.conf.json`` hardcodes — it does not move with
    ``CARGO_TARGET_DIR``, which only affects where Cargo emits the build artifact.
    """
    ext = ".exe" if triple.startswith(("x86_64-pc-windows", "i686-pc-windows")) else ""
    src = os.path.join(cargo_target_dir, triple, "release", "anteloped" + ext)
    dest_dir = os.path.join(repo_root, "target", "tauri-sidecars")
    dest_suffixed = os.path.join(dest_dir, "anteloped-sidecar-" + triple + ext)
    dest_plain = os.path.join(dest_dir, "anteloped-sidecar" + ext)
    return {
        "source": src,
        "dest_dir": dest_dir,
        "destination": dest_suffixed,
        "destination_plain": dest_plain,
    }


def _run(cmd: list[str], cwd: str) -> None:
    print(f"[prepare_tauri_sidecar] running: {' '.join(cmd)}", file=sys.stderr)
    proc = subprocess.run(cmd, cwd=cwd)
    if proc.returncode != 0:
        raise RuntimeError(
            f"command failed with exit {proc.returncode}: {' '.join(cmd)}"
        )


def main() -> int:
    env = dict(os.environ)
    repo_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cargo_target_dir = resolve_cargo_target_dir(repo_root, env)
    triple = resolve_target_triple(env)
    paths = compute_stage_paths(repo_root, cargo_target_dir, triple)
    # Every manual Tauri build also bundles the correct target's notices.
    sys.path.insert(0, repo_root)
    from tools.dependency_notices import generate as generate_notices
    generate_notices(triple)

    # Build the daemon for the resolved triple.
    build_cmd = ["cargo", "build", "--locked", "--release", "-p", "anteloped"]
    # Native builds must use the same host graph as the following Tauri build.
    # Explicit --target on the host otherwise compiles host proc-macros with
    # different linker/RUSTFLAGS settings and duplicates the build graph.
    if triple == host_triple() and not env.get("CARGO_BUILD_TARGET"):
        paths["source"] = os.path.join(cargo_target_dir, "release", "anteloped")
    else:
        build_cmd.extend(["--target", triple])
    _run(build_cmd, cwd=repo_root)

    src = paths["source"]
    if not os.path.isfile(src):
        print(f"[prepare_tauri_sidecar] ERROR: built artifact missing: {src}",
              file=sys.stderr)
        return 1

    os.makedirs(paths["dest_dir"], exist_ok=True)
    # Stage BOTH the triple-suffixed form (Tauri's documented lookup) and the
    # plain base name (fallback used by some Tauri versions). Idempotent.
    for dest in (paths["destination"], paths["destination_plain"]):
        shutil.copy2(src, dest)
        st = os.stat(dest)
        os.chmod(dest, st.st_mode | 0o755)

    print(f"[prepare_tauri_sidecar] staged sidecars in {paths['dest_dir']}")
    # The optional native AFX2DAW rasterizer is our own code. Cabinet DSP is
    # rendered in Rust; no vendor library or Intel helper is bundled.
    if triple.endswith("apple-darwin"):
        sys.path.insert(0, repo_root)
        from tools.prepare_afx2daw_renderer import build as build_editor
        editor=build_editor(os.path.join(cargo_target_dir,"release"))
        for name in ("ac-afx2daw-renderer","ac-afx2daw-renderer-"+triple):
            shutil.copy2(editor,os.path.join(paths["dest_dir"],name))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
