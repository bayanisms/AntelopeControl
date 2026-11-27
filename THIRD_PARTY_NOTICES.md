# Third-party notices

AntelopeControl's original code is licensed under the MIT License in `LICENSE`.
That license does not cover third-party materials or imply affiliation with
Antelope Audio or the makers of the equipment described by the UI.

## Bundled fonts

The console includes unmodified WOFF2 files for the following fonts, licensed
under the SIL Open Font License 1.1. Their copyright notices and complete
licenses are in `licenses/fonts/` and are included in packaged applications.

| Font | Upstream | License file |
| --- | --- | --- |
| Barlow Condensed | https://github.com/jpt/barlow | `BarlowCondensed-OFL.txt` |
| IBM Plex Sans Condensed | https://github.com/IBM/plex | `IBMPlexSansCondensed-OFL.txt` |
| IBM Plex Mono | https://github.com/IBM/plex | `IBMPlexMono-OFL.txt` |
| Share Tech Mono | https://github.com/google/fonts/tree/main/ofl/sharetechmono | `ShareTechMono-OFL.txt` |

## Dependencies

Rust dependencies and their exact versions are recorded in `Cargo.lock`.
Dependency licenses remain with their respective authors. `tools/build_release.sh`
generates a dependency license report and includes it in the release bundle.

## Optional user-owned cabinet data

No Antelope executable, cabinet response library, extracted bytecode, or stock
panel artwork is included in the public source export or application bundles.
The built-in Rust cabinet renderer can read the response data from a compatible
copy of `CabLibMac.dylib` supplied by the user. This file is never loaded as
executable code, uploaded, or included in an exported session. It retains its
original ownership and licensing; it is not part of AntelopeControl's MIT grant.
