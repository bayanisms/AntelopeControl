# Publishing AntelopeControl

This development checkout contains private protocol research and extracted
vendor software in its Git history. Do not push this checkout or use `git
archive` as the public distribution: historical blobs include a file exceeding
GitHub's limit. `.gitignore` cannot remove committed data from old history.

Create the public source tree from the current working files:

```sh
python3 tools/export_public_source.py --output target/public-source
```

The exporter preserves the research checkout and creates a separate, small tree
with no Git history, factory executable/library/artwork, raw capture logs,
preview files, or unrelated local archives. Only Rust's embedded protocol
metadata and bounded offline fixtures are selected from the research data.
Personal home paths and device identities in those fixtures are redacted.
`SOURCE_MANIFEST.json` records the SHA-256 of each exported file.

Review that tree and initialize a **new** Git repository inside it. Publish
that new repository, not the original research repository. For a subsequent
export, choose a new output name; the exporter refuses to overwrite an earlier
release or rewrite private history.

Build from the exported source with `bash tools/build_release.sh`. The GitHub
workflow builds on macOS and Ubuntu 22.04 without the factory application or
cabinet data. It uploads build artifacts; it never publishes releases itself.
The native Linux AppImage has been built and exercised on Fedora 44 with a
physical Discrete 4: automatic serial discovery, all 34 startup GETs, live status
and AFX meter frames, four mixers, 14 routing banks and 36 AFX strips passed.
The public cabinet-data download, checksum verification and extraction passed
without the factory application. The GUI's normal meter-source selection also
completed; gain, phantom power, audio routing and effect mutations were not
tested. Broader distribution and hardware-write validation remain outstanding.
Publish Linux artifacts built by the Ubuntu 22.04 workflow for its older libc
baseline; the locally verified Fedora build requires newer system libraries.

## Optional cabinet data

The application and installers offer an explicit, optional download directly
from Antelope's public HTTPS CDN. The source URL and pinned archive checksum
are recorded in `devices/discrete4/cabinet_download.json`. No serial number,
hardware revision, account login, or cookie is sent. The complete original
archive is verified with SHA-512; only its regular `CabLibMac.dylib` data member
is read, checked against its SHA-256, and stored in the user's application-data
directory. No vendor code is installed or executed. Temporary archive files
are deleted after success or failure.

The download is about 327 MiB and the retained model data about 4 MiB. Importing
a user-owned local data file also works offline. On macOS an existing 1.9.22
installation is discovered automatically. Antelope can change or remove its
public download; failures leave existing data intact and do not block the rest
of the application. Changing sample rate while cabinets are loaded also needs
model data so their DSP can be rebuilt correctly. Update the pinned manifest only after verifying a new
supported package and renderer compatibility.

## Signing

Local macOS releases are ad-hoc signed and are not notarized. Gatekeeper may
require the user to allow first launch in System Settings. Fully seamless macOS
distribution requires a Developer ID signature and notarization using the
publisher's Apple developer account; no signing identity is included here.

## Local macOS toolchain note

A local macOS 27 linker was observed to emit a malformed `LINKEDIT` string pool
for a Rust procedural-macro library. The stable macOS 15 GitHub runner avoids
that toolchain. If an LLVM Mach-O linker is already installed locally, a build
can select it without changing the system developer-tools configuration:

```sh
AC_MACOS_LINKER=/path/to/ld64.lld bash tools/build_release.sh
```

Use the actual installed linker path. The optional compiler wrapper also covers
host macro libraries, which do not inherit target-only linker flags. The wrapper
also leaves the app deployment minimum out of those build-machine libraries;
the packaged app still requires macOS 14. This is a build-machine issue;
it is not an additional dependency for people installing the finished app.

The local bundle sealer also validates every executable with `dyld_info`. If
this toolchain emits a misaligned symbol-string table, an installed LLVM
`llvm-strip` can normalize that metadata before ad-hoc signing. The sealer
checks that every executable section is byte-for-byte unchanged and refuses
to ship an image that still fails validation. Certificate-signed bundles are
preserved, not modified by this local workaround.
