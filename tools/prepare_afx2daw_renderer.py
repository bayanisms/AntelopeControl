"""Build the headless, system-framework-only plugin rasterizer."""
from pathlib import Path
import argparse,subprocess,shutil,platform
ROOT=Path(__file__).resolve().parents[1]
def build(directory=None):
    directory=Path(directory or ROOT/'target/release');directory.mkdir(parents=True,exist_ok=True)
    binary=directory/'ac-afx2daw-renderer'
    subprocess.run(['clang','-arch','arm64','-arch','x86_64','-fobjc-arc','-O2','-Wall','-Wextra','-Werror','-mmacosx-version-min=14.0','-framework','Foundation','-framework','CoreGraphics','-framework','CoreText',str(ROOT/'tools/native/afx2daw_renderer.m'),'-o',str(binary)],check=True)
    return binary
if __name__=='__main__':
    p=argparse.ArgumentParser();p.add_argument('--target-dir',type=Path);a=p.parse_args();print(build(a.target_dir))
