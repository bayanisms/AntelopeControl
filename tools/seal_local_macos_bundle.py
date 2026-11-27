"""Seal a local app ad hoc. Vendor binaries are never bundled.

No Apple account, keychain identity, notarization, network or app launch.
Sign the known helpers explicitly, then the bundle; never use recursive signing.
"""
import argparse
import hashlib
import json
from pathlib import Path
import plistlib
import re
import shutil
import struct
import subprocess
ROOT=Path(__file__).resolve().parents[1]
APP=ROOT/'target/release/bundle/macos/AntelopeControl.app'
IDENTIFIER='com.antelopecontrol.discrete4'
EXECUTABLES=['ac-ui','anteloped-sidecar','ac-afx2daw-renderer']
sha=lambda path:hashlib.sha256(path.read_bytes()).hexdigest()


def sections(raw):
    """Hash every file-backed Mach-O section, independently of signing blobs.

    Headers and link-edit signature records can change during signing. Record
    section identities/addresses/flags too, including zero-fill declarations.
    Only the executable architectures we actually package are accepted.
    """
    if raw[:4]==b'\xca\xfe\xba\xbe':
        count,=struct.unpack_from('>I',raw,4)
        if not 1<=count<=8 or 8+20*count>len(raw):raise ValueError('invalid fat architecture table')
        slices=[]
        for i in range(count):
            cpu,subtype,offset,size,_=struct.unpack_from('>IIIII',raw,8+20*i)
            if offset+size>len(raw):raise ValueError('truncated architecture')
            slices.append((cpu,subtype,raw[offset:offset+size]))
    else:
        if len(raw)<32:raise ValueError('truncated Mach-O header')
        cpu,subtype=struct.unpack_from('<II',raw,4);slices=[(cpu,subtype,raw)]
    result={}
    for cpu,subtype,data in slices:
        if len(data)<32 or data[:4]!=b'\xcf\xfa\xed\xfe' or cpu not in (0x1000007,0x100000c):
            raise ValueError('unexpected packaged executable architecture')
        ncmds,command_bytes=struct.unpack_from('<II',data,16)
        position=32;end=32+command_bytes;records=[]
        if end>len(data):raise ValueError('truncated load commands')
        for _ in range(ncmds):
            if position+8>end:raise ValueError('truncated load command')
            command,size=struct.unpack_from('<II',data,position)
            if size<8 or position+size>end:raise ValueError('invalid load command size')
            if command==0x19:
                if size<72:raise ValueError('truncated segment')
                count,=struct.unpack_from('<I',data,position+64)
                if 72+80*count>size:raise ValueError('truncated section table')
                for i in range(count):
                    at=position+72+80*i
                    name,segment,address,length,offset=struct.unpack_from('<16s16sQQI',data,at)
                    flags,=struct.unpack_from('<I',data,at+64)
                    zero_fill=flags&255 in (1,12,18)
                    if not zero_fill and offset+length>len(data):raise ValueError('truncated section data')
                    digest=None if zero_fill else hashlib.sha256(data[offset:offset+length]).hexdigest()
                    records.append([segment.rstrip(b'\0').decode(),name.rstrip(b'\0').decode(),address,length,flags,digest])
            position+=size
        if position!=end or not records:raise ValueError('incomplete executable section inventory')
        key=f'{cpu:x}:{subtype:x}'
        if key in result:raise ValueError('duplicate executable architecture')
        result[key]=records
    return result


def verify(path,deep=False):
    subprocess.run(['/usr/bin/codesign','--verify','--strict',*(['--deep'] if deep else []),str(path)],
                   check=True,capture_output=True,text=True,timeout=30)


def validate_macho(path):
    result=subprocess.run(['xcrun','dyld_info','-validate_only',str(path)],
        check=False,capture_output=True,text=True,timeout=30)
    # dyld_info reports malformedness in stdout even when its exit code is 0.
    issues=[line.strip() for line in result.stdout.splitlines() if line.startswith('   ')]
    if result.returncode and not issues:raise ValueError('Mach-O validator failed: '+result.stderr+result.stdout)
    return issues


def repair_local_linkedit(path):
    issues=validate_macho(path)
    if not issues:return False
    if any('mis-aligned LINKEDIT string pool' not in issue for issue in issues):
        raise ValueError('malformed generated executable: '+str(path)+': '+repr(issues))
    candidates=[shutil.which('llvm-strip'),'/opt/homebrew/opt/llvm/bin/llvm-strip',
                '/usr/local/opt/llvm/bin/llvm-strip']
    strip=next((p for p in candidates if p and Path(p).is_file()),None)
    if strip is None:
        raise ValueError('Local linker emitted a malformed LINKEDIT table; use stable Xcode or an installed LLVM llvm-strip')
    before=sections(path.read_bytes())
    # Rebuild only symbol/debug metadata in our own generated executable.
    # No executable section may change; signing happens after this check.
    subprocess.run([strip,'--strip-debug',str(path)],check=True,capture_output=True,text=True,timeout=30)
    if sections(path.read_bytes())!=before or validate_macho(path):
        raise ValueError('LINKEDIT normalization failed or changed executable sections')
    return True


def seal(app=APP):
    app=Path(app).resolve()
    if app.suffix!='.app' or not app.is_relative_to(ROOT):raise ValueError('local bundle must be inside this project')
    info=plistlib.loads((app/'Contents/Info.plist').read_bytes())
    if info.get('CFBundleIdentifier')!=IDENTIFIER:raise ValueError('unexpected bundle identity')
    directory=app/'Contents/MacOS'
    paths={name:directory/name for name in EXECUTABLES}
    library=app/'Contents/Resources/cabinet/CabLibMac.dylib'
    if library.exists() or library.is_symlink():raise ValueError('vendor cabinet data must not be bundled')
    for path in paths.values():
        if path.is_symlink() or not path.is_file() or not path.resolve().is_relative_to(app):
            raise ValueError('unexpected bundled executable')
    before={name:{'sha256':sha(path),'sections':sections(path.read_bytes())} for name,path in paths.items()}
    details=subprocess.run(['/usr/bin/codesign','--display','--verbose=4',str(app)],capture_output=True,text=True,timeout=10)
    # A local build helper must never replace an existing certificate signature.
    if 'Authority=' in details.stderr:
        verify(app,True)
        for name in EXECUTABLES[1:]:verify(paths[name])
        if any(validate_macho(path) for path in paths.values()):raise ValueError('certificate-signed bundle contains malformed executables; preserved unchanged')
        return {'mode':'existing_certificate_signature_preserved','bundle':str(app),'vendor_library_bundled':False}
    normalized=[name for name,path in paths.items() if repair_local_linkedit(path)]
    already_sealed=False
    try:
        verify(app,True)
        for name,path in paths.items():
            verify(path)
            metadata=subprocess.run(['/usr/bin/codesign','--display','--verbose=4',str(path)],
                check=True,capture_output=True,text=True,timeout=10).stderr
            expected=IDENTIFIER if name=='ac-ui' else IDENTIFIER+'.'+name
            flags=re.search(r'flags=0x([0-9a-fA-F]+)',metadata)
            if f'Identifier={expected}\n' not in metadata or not flags or int(flags[1],16)&0x10000:
                raise ValueError('local signing policy differs')
        already_sealed=True
    except (subprocess.CalledProcessError,ValueError):
        for name in EXECUTABLES[1:]:
            subprocess.run(['/usr/bin/codesign','--force','--sign','-','--timestamp=none','--options=0x0',
                '--identifier',IDENTIFIER+'.'+name,str(paths[name])],check=True,capture_output=True,text=True,timeout=30)
        subprocess.run(['/usr/bin/codesign','--force','--sign','-','--timestamp=none','--options=0x0',
            '--identifier',IDENTIFIER,str(app)],check=True,capture_output=True,text=True,timeout=30)
    verify(app,True)
    after={}
    for name,path in paths.items():
        verify(path)
        current=sections(path.read_bytes())
        if current!=before[name]['sections']:raise ValueError('signing changed executable sections: '+name)
        after[name]={'before_sha256':before[name]['sha256'],'after_sha256':sha(path),'all_sections_unchanged':True,'sections':current}
    return {'mode':'ad_hoc_local','bundle':str(app),'bundle_signature_verified':True,'already_sealed':already_sealed,'notarized':False,
        'hardened_runtime':False,'vendor_library_bundled':False,
        'executables':after,'linkedit_normalized':normalized,'network_used':False,'gui_started':False}


if __name__=='__main__':
    parser=argparse.ArgumentParser();parser.add_argument('--app',type=Path,default=APP);parser.add_argument('--report',type=Path)
    args=parser.parse_args();report=seal(args.app)
    if args.report:args.report.write_text(json.dumps(report,indent=2)+'\n')
    print(json.dumps({k:v for k,v in report.items() if k!='executables'}))
