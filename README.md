# UxCast

Mirror the Linux desktop (screen and sound) to a [UxPlay](https://github.com/FDH2/UxPlay)
AirPlay receiver, e.g. a Raspberry Pi on a TV.

UxCast is not affiliated with or endorsed by Apple. It does not implement
FairPlay, so **Apple TV and other Apple receivers do not work**, only UxPlay
started with `-open` (an option for senders without FairPlay; not yet in
upstream UxPlay).

## Features

- Screen: X11 or Wayland (via the desktop's ScreenCast portal), scaled to the
  output size with black bars, never stretched.
- Sound: whatever the default output plays (PulseAudio/PipeWire monitor).
- Video: H.264, or H.265 if the receiver accepts it (UxPlay `-h265`) and a
  hardware encoder works. Encoders: NVIDIA NVENC, VA-API (Intel, AMD),
  x264, OpenH264.
- Icon in the panel while streaming, with a menu to stop. On GNOME and KDE with
  Wayland it is the desktop's own; elsewhere the panel must support
  StatusNotifier icons (most do). Icon themes can replace it (`uxcast-tray`).
- Ends cleanly when the receiver disappears.

## Requirements

- GStreamer 1.24 or newer with the base, good, bad and ugly plugins
  (`ximagesrc`, `pipewiresrc`, `pulsesrc`, an encoder).
- On Wayland: `xdg-desktop-portal` with a backend for your desktop.
- With VA-API: access to `/dev/udmabuf`, if possible; saves memory traffic.
- Rust (to build).

## Build

```sh
cargo build --release
```

## Use

```sh
uxcast scan                       # list receivers
uxcast cast                       # mirror to the only receiver, until Ctrl+C
uxcast cast "Living Room" -t 60   # to a named receiver, for 60 s
uxcast capture -t 5               # test capture and encoding, no receiver
```

On Wayland the desktop asks once which screen to share.
Options (size, frame rate, bit rate, codec, encoder, sources): `uxcast cast --help`.

## Limitations

- No password or PIN pairing, no FairPlay.
- Sound is sent uncompressed (ALAC verbatim, about 1.4 Mbit/s).
- Raspberry Pi 4: UxPlay cannot decode H.265 there in hardware; leave
  `-h265` off. Start UxPlay with `-srgb no`, otherwise 1080p plays at a
  few frames per second.
- VA-API on GNOME/Wayland adds about 85 ms latency (x264: about 16 ms).

## License

GPL-3.0-or-later
