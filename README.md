<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="data/uxcast-logo-dark.svg">
    <img src="data/uxcast-logo.svg" alt="UxCast" width="440">
  </picture>
</p>

[![License: GPL-3.0-or-later](https://img.shields.io/badge/License-GPL--3.0--or--later-blue.svg)](LICENSE) ![Platform](https://img.shields.io/badge/Platform-Linux%20%7C%20Windows%20%7C%20Android-lightgrey.svg) ![Rust 1.85+](https://img.shields.io/badge/Rust-1.85%2B-blue.svg) ![Made with AI](https://img.shields.io/badge/Made%20with-AI-orange.svg)

**Mirror your Linux or Windows desktop or your Android device – picture and
sound – to a Linux machine**, e.g. a Raspberry Pi on a TV. The receiver is
[UxPlay](https://github.com/FDH2/UxPlay), the open-source AirPlay server.

[Project page](https://stsichler.github.io/UxCast/)

> **Made entirely with AI:** UxCast is vibe-coded – all of its code, tests and
> documentation were written by [Claude](https://claude.ai) (Anthropic),
> directed by its author.

```console
$ uxcast cast "Living Room"
connecting to Living Room (192.0.2.10:7000)
video: H.264 (vah264enc)
streaming (Ctrl+C to stop)
```

## Receiver

UxCast needs two changes to UxPlay that are not in upstream yet:

- [`open-mode`](https://github.com/stsichler/UxPlay/tree/open-mode) (required):
  the option `-open`, which accepts senders without Apple's FairPlay.
- [`alac-screen-sync`](https://github.com/stsichler/UxPlay/tree/alac-screen-sync)
  (recommended): keeps the sound in time with the picture.

Merge both branches, build UxPlay as its README describes, and start it with:

```sh
uxplay -open -key          # add -pin to pair by PIN, see "Security"
```

**Apple TV and other Apple receivers do not work**: they require FairPlay,
which UxCast deliberately does not implement.

On a Raspberry Pi 4 add `-srgb no`, otherwise 1080p plays at a few frames per
second, and leave `-h265` off.

## Features

- Screen: X11, Wayland (via the desktop's ScreenCast portal), Windows or Android; on
  computers also a single monitor or window, which may change its size meanwhile.
- Scaled to the output size with black bars. Without bars: `--zoom fill` cuts off
  the edges (good for films on a 16:10 screen), `--zoom stretch` distorts the picture.
- Sound: whatever the default output plays (PulseAudio, PipeWire or
  Windows), or the apps on Android, compressed without loss.
- Video: H.264, or H.265 if the receiver accepts it (UxPlay `-h265`) and a
  hardware encoder works. Encoders: NVIDIA NVENC, Intel Quick Sync,
  AMD, on Linux VA-API (Intel, AMD), and that of the Android device; in software x264 and
  OpenH264 (Linux) or the encoder of Windows.
- Plays 100 ms late to even out the network; `--latency` changes that.
- Constant memory use: buffers are created at the start and then reused.
- Icon in the panel or taskbar while streaming, with a menu to stop. On GNOME and KDE with
  Wayland it is the desktop's own; elsewhere the panel must support
  StatusNotifier icons (most do). Icon themes can replace it (`uxcast-tray`).
  On Windows 11 it stays visible unless you hide it in the taskbar settings.
- Streams only to receivers you trust, see [Security](#security).
- Ends cleanly when the receiver disappears.

## Install

Packages for x64 and ARM64 are on the
[releases page](https://github.com/stsichler/UxCast/releases):

- **Android 10 or newer:** `uxcast-…-android.apk`, for devices with ARM processor (64 or
  32 bit). Android asks whether your browser or file manager may install apps.
- **Windows 11:** `uxcast-…-setup.exe`, with GUI and command-line tool. Then start UxCast in
  the Start menu, or use `uxcast` in a new terminal.
  It is not signed yet, so Windows may warn: *More info*, *Run anyway*.
- **Debian 12, Ubuntu 24.04 or newer:** `sudo apt install ./uxcast_….deb`
- **Fedora:** `sudo dnf install ./uxcast-….rpm`
- **openSUSE Leap 16, Tumbleweed:** `sudo zypper install --allow-unsigned-rpm ./uxcast-….rpm`
- **Arch Linux:** the [recipe](packaging/arch/PKGBUILD) builds a package, without the
  GUI: `makepkg -si`

- **GUI (`.deb`, `.rpm`):** the package `uxcast` is only the command-line tool. Also
  install one of these, not both:
  - `uxcast-gui-slint`: for any desktop, needs few other packages.
  - `uxcast-gui-gtk`: for GNOME. Needs Debian 13, Ubuntu 24.04 or newer.
- **Any Linux, without installing libraries on the system:** the
  [Flatpak](https://flatpak.org/setup/):
  `flatpak install --user ./uxcast-….flatpak`. It has the GUI, too. In a terminal, use
  `flatpak run --command=uxcast io.github.stsichler.UxCast` instead of `uxcast`. It keeps its
  own list of known receivers.

The `.rpm` also installs on AlmaLinux 10, but without RPM Fusion or similar it
needs a graphics card that encodes.

## Requirements

The packages bring what is needed.

Optional: a GPU that encodes video. Without one the CPU does it.

**Windows 11 (64 bit):** the [Visual C++
Redistributable](https://aka.ms/vc14/vc_redist.x64.exe) from Microsoft. Many
programs install it, so you probably have it; without it Windows reports that
`VCRUNTIME140.dll` is missing.

**Linux:**

- GStreamer 1.22 or newer with the base, good, bad and ugly plugins.
- Avahi (`avahi-daemon`) to find receivers; `HOST:PORT` works without.
- On Wayland: PipeWire with its GStreamer plugin, and `xdg-desktop-portal` with
  a backend for your desktop that supports ScreenCast.
- Optional, for VA-API: access to `/dev/udmabuf`; saves memory traffic.
- Older Intel graphics on Debian and Ubuntu encode only with the package
  `intel-media-va-driver-non-free`.
- Optional, for Quick Sync (`--encoder qsv`): Intel's runtime, on Debian and Ubuntu
  `libmfx-gen1.2`. VA-API uses the same hardware without it.
- An encoder is missing in `uxcast encoders` after installing its driver: delete GStreamer's
  cache, `rm -r ~/.cache/gstreamer-1.0`.

On Debian and Ubuntu:

```sh
sudo apt install gstreamer1.0-plugins-{base,good,bad,ugly} gstreamer1.0-pipewire avahi-daemon
```

## Build

Needs Rust 1.85 or newer, and:

- Windows: Visual Studio Build Tools.
- Linux: a C linker, `pkg-config` and the GStreamer development files (Debian
  and Ubuntu: `build-essential pkg-config libgstreamer1.0-dev
  libgstreamer-plugins-base1.0-dev`; Ubuntu 24.04 has Rust as `rustc-1.85`,
  `cargo-1.85`).

```sh
cargo build --release    # creates target/release/uxcast
```

The GUI, `uxcast-gui`, starts the `uxcast` next to it, else the one in `PATH`:

```sh
cargo build --release --manifest-path gui/Cargo.toml --target-dir target
```

It is made with [Slint](https://slint.dev/) and needs Rust 1.95, on Linux also
`libfontconfig-dev`. On Linux with an older Rust (1.85 or newer), or to fit GNOME, make it
with GTK 4 and libadwaita 1.5 or newer (`libadwaita-1-dev`): add
`--no-default-features --features gtk`.

`packaging/linux/local.sh` builds packages to try (`.deb`, `.rpm`, Flatpak; needs Docker).

For Android, `cd android && ./gradlew installDebug` builds the app and installs it on the
connected device. Needs JDK 17 or newer, the Android SDK (platform 36) with NDK r28, its folder in
`ANDROID_HOME`, and `rustup target add` with `aarch64-linux-android armv7-linux-androideabi
x86_64-linux-android i686-linux-android`. `packaging/android/build.sh` builds the package.

If capturing or encoding fails on Windows, try GStreamer instead: install
[it](https://gstreamer.freedesktop.org/download/) (MSVC, tested with 1.28), put
its `bin` folder in `PATH` and its `lib\pkgconfig` in `PKG_CONFIG_PATH`, and
build with `--features gstreamer`. `--features software-encoders` also adds
x264 and OpenH264; releases leave them out because of patents.

## Use

```sh
uxcast scan                       # list receivers
uxcast cast                       # mirror to the only receiver, until Ctrl+C
uxcast cast "Living Room" -t 60   # to a named receiver, for 60 s
uxcast sources                    # list monitors and windows
uxcast encoders                   # list the video encoders of this computer
uxcast cast --window "Player"     # only the window with this in its title
uxcast capture -t 5               # test capture and encoding, no receiver
```

The GUI has frame rate, scaling, bit rate, latency and encoder in its menu under *Settings*, and
remembers them.

Without `--monitor`, X11 sends several monitors as one wide picture, Windows only the
primary one.

On Wayland the desktop asks once which screen to share. `--monitor ask` asks again,
`--window ask` offers windows.
All commands and parameters: `uxcast --help`.

### Android

Choose the receiver in the app and start. The tile *UxCast* for the quick settings does the
same from within any app.

- Android asks each time whether UxCast may capture the screen.
- For the sound it asks for the microphone, which UxCast does not use. Apps can forbid
  capturing their sound.
- While the lock screen is shown, the receiver gets a black picture, so nobody can read your
  PIN. Newer versions of Android may end the stream instead.

### For other programs

For example a graphical interface can use `scan --json`, `sources --json`,
`encoders --json`, and `cast --json`. The latter reports one JSON object per line, and reads from
standard input: `yes` or `no` after `ask_trust`, the PIN after `ask_pin`, and `stop`.
It also stops when standard input is closed. The events are in
[`src/status.rs`](src/status.rs).

## Security

Picture and sound are encrypted. To make sure that they go to the right
device, UxCast remembers the key of each receiver, as ssh does:

- **New receiver:** UxCast asks for the PIN the receiver shows (UxPlay `-pin`),
  otherwise whether you trust its key. On the receiver, `openssl pkey -in
  ~/.uxplay.pem -noout -text_pub` prints the key to compare.
- **Changed key:** UxCast refuses to connect. If you know the reason:
  `uxcast forget "Living Room"`; on Android delete the data of the app.
- **Start UxPlay with `-key`.** Without it, anyone on the network can compute
  the receiver's private key; UxCast warns about that. Other users of the
  receiver should not read the key: `chmod 600 ~/.uxplay.pem`.
- With `-pin -reg`, UxPlay accepts only paired senders. `-pin` applies to Apple
  devices, too.

Trusted receivers are in `~/.config/uxcast/known_receivers` (Windows:
`%APPDATA%\uxcast\known_receivers`). Scripts can use
`--accept-new`, which trusts unknown receivers without asking.

Not hidden: that you are streaming, how much, the picture size and your host
name.

## Limitations

- No Apple TV or other Apple receivers: they require FairPlay, which UxCast does
  not support.
- No DRM-protected content: such films, e.g. from streaming services, usually
  stay black. UxCast does not circumvent that.
- Sound only as ALAC (lossless), 44.1 kHz, 16 bit, stereo: no AAC, no surround.
- Picture without HDR, 8 bit per colour.
- A single window comes without its menus and dialogs, as these are windows of their own.
- One receiver per cast.
- The TV lags behind by 100 ms or more: fine for films, not for fast games.
- The sound keeps playing on the computer or Android device, too.
- No password (UxPlay `-pw`); use `-pin`.

## Development

```sh
cargo test                        # needs neither network nor display
scripts/check-env.sh              # checks tools and GStreamer elements
scripts/release-files.sh TAG      # license texts and full source for a release
git tag v1.2.3 && git push origin v1.2.3   # GitHub builds all packages and drafts a release
```

Issues and pull requests are welcome.

**Packagers:** This project does not submit UxCast to distributions, as some do not
accept code made with AI. If you package it: build with `--locked`, the icon is
`data/uxcast.svg`.

## Donate

If you like UxCast, you can
[donate with PayPal](https://www.paypal.com/donate/?hosted_button_id=9HJ3VR6HER26L).

## License

[GPL-3.0-or-later](LICENSE). Programs built with Slint, as a whole: GPL-3.0-only, as Slint.

The letters of the logo are based on the font
[Montserrat](https://github.com/JulietaUla/Montserrat) (SIL Open Font License
1.1).

UxCast is not affiliated with or endorsed by Apple. AirPlay and Apple TV are
trademarks of Apple Inc.
