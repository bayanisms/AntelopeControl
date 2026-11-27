#!/usr/bin/env python3
"""Make a small source-only release, without publishing private Git history.

The research checkout is preserved. Run this after making source changes, then
publish the exported directory as a NEW repository. Never push this checkout's
old history: it contains vendor software and an oversized capture.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil

ROOT = Path(__file__).resolve().parents[1]
ROOT_FILES = ['Cargo.toml', 'Cargo.lock', 'README.md', 'LICENSE', 'THIRD_PARTY_NOTICES.md', '.gitignore', '.gitattributes']
TOOLS = ['rustc_with_linker.sh', 'build_release.sh', 'dependency_notices.py', 'export_public_source.py', 'prepare_tauri_sidecar.py',
         'prepare_afx2daw_renderer.py', 'seal_local_macos_bundle.py', 'package_macos_installer_dmg.sh',
         'package_unsigned_dmg.sh', 'native/afx2daw_renderer.m', 'test_cabinet_setup.cjs']
INCLUDE = re.compile(r'include_(?:str|bytes)!\(\s*"([^"\n]+)"')
SECRET = re.compile(r'AKIA[0-9A-Z]{16}|gh[pousr]_[A-Za-z0-9]{30,}|sk-[A-Za-z0-9_-]{35,}|BEGIN (?:RSA |OPENSSH |EC )?PRIVATE KEY')


def export(output):
    output = output.resolve()
    if not output.is_relative_to(ROOT / 'target') or output == ROOT / 'target':
        raise ValueError('Choose a new directory under target/')
    if output.exists():
        raise ValueError('Export directory already exists; choose a new name')
    selected = {ROOT / name for name in ROOT_FILES if (ROOT / name).is_file()}
    for folder in ['crates', 'installer', 'licenses', '.github']:
        for path in (ROOT / folder).rglob('*'):
            if path.is_file() and not path.is_symlink() and not any(part in {'.preview-tmp', 'gen', '__pycache__', '.DS_Store'} for part in path.parts):
                if not path.name.endswith(('.bk', '.pyc')):
                    selected.add(path)
    selected.update(ROOT / 'tools' / name for name in TOOLS)
    # Include exactly the protocol metadata and small fixtures referred to by
    # Rust, including cfg(test) includes so test compilation remains possible.
    for path in list(selected):
        if path.suffix == '.rs':
            for relative in INCLUDE.findall(path.read_text()):
                dependency = (path.parent / relative).resolve()
                if not dependency.is_relative_to(ROOT) or not dependency.is_file():
                    raise ValueError('Missing or external embedded input: ' + relative)
                selected.add(dependency)
    selected.add(ROOT / 'devices/discrete4/report_format.json')
    selected.add(ROOT / 'docs/PUBLISHING.md')
    selected.update(p for p in (ROOT / 'docs/screenshots').glob('*.png') if p.is_file())
    # Redact identities in historical offline fixtures without modifying the
    # private evidence. Consistent replacement preserves fixture relationships.
    serials = set()
    def identifiers(value):
        if isinstance(value, dict):
            for key, item in value.items():
                if re.fullmatch(r'(device_)?serial(_number)?|device_sn', key) and isinstance(item, str) and re.fullmatch(r'\d{10,20}', item) and set(item) != {'0'}:
                    serials.add(item)
                identifiers(item)
        elif isinstance(value, list):
            for item in value:
                identifiers(item)
    for path in selected:
        if path.suffix == '.json':
            identifiers(json.loads(path.read_text()))
    replacements = {serial: 'PUBLIC' + str(index + 1).zfill(7) for index, serial in enumerate(sorted(serials))}
    output.mkdir(parents=True)
    manifest = {}
    try:
        for source in sorted(selected):
            relative = source.relative_to(ROOT)
            if source.is_symlink() or source.stat().st_size > 8 * 1024 * 1024:
                raise ValueError('Refusing symlink/large file: ' + str(relative))
            data = source.read_bytes()
            if source.suffix not in {'.bin', '.png', '.icns', '.woff2'}:
                text = data.decode('utf-8')
                if SECRET.search(text):
                    raise ValueError('Possible credential in ' + str(relative))
                for serial, replacement in replacements.items():
                    text = text.replace(serial, replacement)
                text = text.replace(str(Path.home()), '/home/antelopecontrol')
                data = text.encode()
            destination = output / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(data)
            destination.chmod(source.stat().st_mode & 0o777)
            manifest[str(relative)] = hashlib.sha256(data).hexdigest()
        (output / 'SOURCE_MANIFEST.json').write_text(json.dumps(manifest, indent=2) + '\n')
    except Exception:
        shutil.rmtree(output)
        raise
    print(json.dumps({'directory': str(output), 'files': len(manifest), 'bytes': sum((output / p).stat().st_size for p in manifest),
                      'vendor_binaries': False, 'private_git_history': False, 'redacted_device_identities': len(serials)}, indent=2))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, default=ROOT / 'target/public-source')
    export(parser.parse_args().output)
