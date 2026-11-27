# AntelopeControl

[Download the latest release](https://github.com/bayanisms/AntelopeControl/releases/latest)

An alternative control panel for the original Antelope Audio **Discrete 4**,
with deeper control and an easier-to-use console. Built with a Rust backend
for a lighter, faster app on macOS and Linux.

Control preamps, mixers and outputs, assign onboard FPGA effect racks to any
input within the interface's available capacity, and connect sources and
destinations in a visual patchbay. Save complete setups as scenes and keep
everything together in one console, with a silver skin enabled by default.

AntelopeControl talks directly to your interface over USB. The factory control
panel does not need to run, including on Linux.

> Unofficial project. Not affiliated with, endorsed by or supported by
> Antelope Audio. "Antelope Audio" and "Discrete 4" are trademarks of their
> owner and are used here only to describe compatibility. Use at your own risk.

![Inputs](docs/screenshots/inputs.png)

## Why

- **Lighter.** A small native app with a Rust backend,
  instead of a launcher, a background server and a heavyweight panel.
- **Better layout.** One DAW-style console: channel strips, faders, meters and
  the effects rack sit where you would expect them on a mixer.
- **More customizable.** Hide the strips you do not use, name your scenes,
  pick which inputs show in the effects view, and keep your own sessions.
- **Scriptable.** Everything the UI does goes through a local daemon that the
  `acctl` command-line tool can drive too.
- **Careful with the hardware.** Every write is read back and verified before
  the UI shows it as applied.

## The console

| Tab | What it does |
| --- | --- |
| **Inputs** | The four preamps: gain, input type (mic / line / instrument), 48 V phantom power, polarity, plus input metering. |
| **Outputs** | Monitor and headphone volumes, mute, dim and mono, line outputs and output trims with meters. |
| **Mixers** | The four low-latency mixers: level, pan, solo and mute per channel, stereo links, master faders and reverb sends. |
| **AFX** | The onboard effects racks: load, reorder, bypass and edit preamp, EQ, compressor, amp and cabinet models per channel. |
| **Patchbay** | The routing matrix: send any source to any destination, with availability checks so impossible routes cannot be made. |
| **Scenes** | Save, recall, rename, import and export complete setups. |

Clock source, sample rate and the device settings live in the top bar.

### Screenshots

Every page below was captured from the native Linux app with a real Discrete 4
connected, using the default silver skin.

| | |
| --- | --- |
| ![Inputs](docs/screenshots/inputs.png) Inputs | ![Outputs](docs/screenshots/outputs.png) Outputs |
| ![Mixers](docs/screenshots/mixers.png) Mixers | ![AFX](docs/screenshots/afx.png) AFX |
| ![Patchbay](docs/screenshots/patchbay.png) Patchbay | ![Scenes](docs/screenshots/scenes.png) Scenes |

## Scope

The goal is everything the stock panel does over **USB**.

Out of scope: features that only exist over Thunderbolt, such as the
Thunderbolt latency settings and AFX2DAW plugin audio.

## Status

- **macOS (Apple silicon):** working, and the platform the app is developed
  and tested on with real hardware.
- **Linux (x86_64):** the native AppImage, first-launch setup, automatic USB
  detection, startup state reads and live meters have been verified on Fedora 44
  with a real Discrete 4. Cabinet-data download and extraction also work without
  the factory app. Broader distribution and hardware-write testing remain
  experimental. See [Linux notes](#linux-notes).
- **Windows:** not available yet. The daemon talks to the app over Unix
  sockets, which need a named-pipe port before an installer can be produced.

The app detects the attached Discrete 4 on its own (by USB vendor/product ID
and control interface); no serial number is built in. It waits if nothing is
plugged in, connects when a unit appears, and refuses to pick if more than one
is attached. It has only been tested against one unit and one firmware, so
treat it as unverified on yours; see the safety model below.

## Installing

Setup is guided on both systems: it puts the app in place, looks for the
Discrete 4 on USB (vendor `23e5`, product `a270`) and says what is wrong if
it cannot see it. The interface does not need to be attached during setup,
and your sessions and settings are not touched.

### macOS

Open `AntelopeControl_<version>_aarch64_installer.dmg` and double-click
**Install AntelopeControl**. Needs an Apple silicon Mac with macOS 14 or
newer. It copies the app into `/Applications` (or `~/Applications` if that is
not writable, so no administrator password), checks that the copy is intact,
looks for the interface and warns if the stock control software is running.
macOS needs no driver, rule or background service for the control app. The installer also offers an optional download of cabinet model data directly from Antelope; an existing compatible factory installation is detected automatically.

The app and the installer are ad-hoc signed, not notarized. If macOS refuses
to run the installer, run it from Terminal:

```bash
bash "/Volumes/AntelopeControl/Install AntelopeControl.command"
```

On first launch, macOS blocks the app once; allow it under System Settings >
Privacy & Security > Open Anyway. Dragging the app onto the Applications
shortcut in the disk image works too.

| Option | Effect |
| --- | --- |
| `--detect` | Only look for the interface; change nothing. |
| `--uninstall` | Remove the app. Sessions and settings are kept. |
| `--yes` | Answer yes to the ordinary questions. |
| `--dest DIR` | Install into `DIR` instead of the Applications folder. |
| `--help` | List every option. |

### Linux

```bash
chmod +x AntelopeControl_<version>_amd64.AppImage
APPIMAGE_EXTRACT_AND_RUN=1 ./AntelopeControl_<version>_amd64.AppImage
```

This command also works without FUSE installed. The applications-menu entry
and installed launcher use the same portable mode.

The AppImage is its own installer. On first launch it shows a setup screen
with three steps:

- **Install the app:** copies the AppImage to
  `~/.local/share/antelopecontrol/`, adds a launcher in `~/.local/bin` and an
  entry in your applications menu. No password needed, and optional: the
  downloaded file also runs from wherever it is.
- **Allow access to the interface:** writes the udev rule that lets your user
  open the interface (`/etc/udev/rules.d/70-discrete4.rules`) and reloads
  udev. This is the only step that asks for your password (through `pkexec`;
  without it the screen shows a command to run in a terminal instead).
- **Find the interface:** looks for it on USB and checks that its `hidraw`
  node is accessible.

A fourth, optional step downloads cabinet model data directly from Antelope. It needs no account, device identifier, factory application, macOS, or Wine. You can skip it and use the other controls immediately.

The screen comes back on later launches only while something is still
missing, and can be reopened from the settings. The AppImage bundles the
libraries it needs, but only runs on distributions at least as new as the
one it was built on.

To remove the app, delete `~/.local/share/antelopecontrol/`,
`~/.local/bin/antelopecontrol` and the `antelopecontrol` entries under
`~/.local/share/applications` and `~/.local/share/icons`. Sessions and
settings are kept.

## Architecture

| Part | Role |
| --- | --- |
| `crates/anteloped` | Rust daemon that owns the USB HID control endpoint and serves a local socket. |
| `crates/ac-ui` | Tauri app with the console UI. It starts and owns its own daemon. |
| `crates/acctl` | Command-line client for scripting and inspection. |
| `crates/ac-proto`, `ac-device`, `ac-ipc`, `ac-schema` | Protocol encoding, HID transport, IPC and the control schema. |
| `devices/discrete4` | Device description: request formats and qualification evidence. |

## Building

Requirements: a recent Rust toolchain, the Tauri CLI
(`cargo install tauri-cli`), and Xcode command-line tools on macOS.

```bash
python3 tools/prepare_tauri_sidecar.py
cargo build --release -p anteloped -p acctl -p ac-ui
```

For a native installer build, including dependency license notices:

```bash
bash tools/build_release.sh
```

The script stages the sidecar and bundles licenses. For a manual Tauri build:

```bash
cd crates/ac-ui && cargo tauri build --target aarch64-apple-darwin --bundles app
```

```bash
./tools/package_unsigned_dmg.sh
```

For the disk image with the guided installer (see
[Installing](#installing)) run this instead:

```bash
./tools/package_macos_installer_dmg.sh
```

Disk images are written to `target/release/bundle/dmg/`. They are ad-hoc
signed, not notarized, so macOS will ask you to confirm the first launch.

On Linux, install the WebKitGTK 4.1, GTK 3, libsoup 3, librsvg and libudev
development packages plus `patchelf`, then build the AppImage:

```bash
cd crates/ac-ui && NO_STRIP=true cargo tauri build --bundles appimage
```

It is written to `target/release/bundle/appimage/`.

## Linux notes

- The AppImage only runs on distributions at least as new as the one it was
  built on (it links against that system's glibc).
- Cabinet impulse responses are rendered in Rust on both platforms. The renderer
  needs optional response data: use **Settings > Cabinet models** to download it
  directly from Antelope (327 MiB download, about 4 MiB retained) or import your
  existing `CabLibMac.dylib` from panel 1.9.22. No factory code is executed. All
  other controls work without this data.
- The interface is reached through `hidraw`, which is root-only by default.
  The setup screen adds the rule that allows your user; to do it by hand, put
  this in `/etc/udev/rules.d/70-discrete4.rules`:

  ```
  KERNEL=="hidraw*", ATTRS{idVendor}=="23e5", ATTRS{idProduct}=="a270", TAG+="uaccess"
  ```

  Then run `sudo udevadm control --reload-rules && sudo udevadm trigger` and
  replug the interface.

## Running

Open the app; it starts its own daemon and shuts it down again on quit. The
stock control panel must not be running at the same time, because only one
program can own the control endpoint.

For scripting, run the daemon yourself and talk to it with `acctl`:

```bash
./target/release/anteloped --socket /tmp/anteloped.sock
```

In this default mode the daemon only reads from the interface and every
hardware editor stays disabled.

## Safety model

- The standalone daemon is read-only by default and needs an explicit opt-in
  to write. The packaged app opts in for you and controls whichever single
  Discrete 4 is attached.
- Every write is `GET → SET → verification GET`. State is committed only when
  the readback matches; a transport or verification failure revokes all write
  authority until the device is re-read.
- Write capabilities are scoped per field and address, and only cover
  controls that have been qualified on real hardware.
- The app only ever restarts a daemon it started itself. External daemons are
  never killed or restarted.

## Tests

```bash
cargo test --locked -p anteloped --lib ipc_transport::tests
cargo test --locked -p ac-device --lib cabinet_data::tests
node tools/test_cabinet_setup.cjs
```

These checks validate bounded IPC, optional cabinet-data handling and its setup
UI without touching hardware. The complete release-build checks are in
`.github/workflows/build.yml`.

## More

See [publishing notes](docs/PUBLISHING.md) for the source-only export, build
workflow, optional cabinet-data download, and signing requirements.

Original code is licensed under [MIT](LICENSE). Bundled font and dependency
notices are described in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
