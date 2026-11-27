#!/usr/bin/env python3
"""Collect dependency license texts for the target's production dependency graph."""
import argparse
import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]


def generate(triple=None):
    if triple is None:
        info = subprocess.check_output(['rustc', '-vV'], text=True)
        triple = next(line.split(': ', 1)[1] for line in info.splitlines() if line.startswith('host: '))
    metadata = json.loads(subprocess.check_output(
        ['cargo', 'metadata', '--locked', '--format-version=1', '--filter-platform', triple], cwd=ROOT))
    packages = {p['id']: p for p in metadata['packages']}
    nodes = {n['id']: n for n in metadata['resolve']['nodes']}
    pending = [p['id'] for p in packages.values() if p['name'] in {'ac-ui', 'anteloped', 'acctl'}]
    seen = set()
    while pending:
        current = pending.pop()
        if current in seen:
            continue
        seen.add(current)
        for dependency in nodes[current]['deps']:
            if any(k['kind'] != 'dev' for k in dependency['dep_kinds']):
                pending.append(dependency['pkg'])
    sections = ['AntelopeControl dependency notices\nTarget: ' + triple + '\n']
    for package in sorted((packages[p] for p in seen if p not in metadata['workspace_members']), key=lambda p: (p['name'], p['version'])):
        sections.append('\n' + '=' * 72 + '\n' + package['name'] + ' ' + package['version'])
        sections.append('License: ' + (package['license'] or 'See upstream license'))
        if package['repository']:
            sections.append('Source: ' + package['repository'])
        root = Path(package['manifest_path']).parent
        licenses = {p for pattern in ['LICENSE*', 'LICENCE*', 'COPYING*', 'NOTICE*'] for p in root.glob(pattern) if p.is_file()}
        if package['license_file']:
            licenses.add(root / package['license_file'])
        for license_file in sorted(licenses):
            if license_file.stat().st_size <= 1024 * 1024:
                sections.append('\n' + license_file.name + '\n' + license_file.read_text(errors='replace'))
    output = ROOT / 'licenses/dependencies.txt'
    output.parent.mkdir(exist_ok=True)
    output.write_text('\n'.join(sections) + '\n')
    return output


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--target')
    args = parser.parse_args()
    print(generate(args.target))
