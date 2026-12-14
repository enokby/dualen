# Dualen

<img src="assets/dualen-256.png" alt="" width="96">

Casts a screen of your computer, with sound, to an Android TV (or any
Chromecast-compatible device with a screen) over your local network. No app is
needed on the TV. Runs on Windows, Ubuntu and macOS.

## Install

Download the installer for your system from the repository's **Releases** page.

| System | File | Notes |
|---|---|---|
| Windows 10/11 | `Dualen-<version>-windows-x64-setup.exe` | Not code-signed: SmartScreen asks you to confirm (**More info**, then **Run anyway**). |
| Ubuntu 24.04 or later | `Dualen-<version>-ubuntu-amd64.deb` | `sudo apt install ./Dualen-<version>-ubuntu-amd64.deb` |

ffmpeg is included in the Windows installer. On Ubuntu it is installed as a
dependency. There is no macOS installer; see [Building](#building).

## Using it

Start Dualen. Its icon appears in the notification area or menu bar (on
Windows it may be under the `^` overflow arrow). Click it:

- every display connected to the PC is listed, and each one opens the list of
  TVs it can be cast to;
- **Stop casting** closes the player on the TV;
- **Search for TVs again**, **Open log** and **Quit** do what they say.

The icon turns green while casting. One display is cast at a time.

While casting, the PC's speakers are muted so sound only comes from the TV,
and restored when casting stops. If Dualen is killed instead of quit, unmute
by hand. On Windows, you can select another output in the sound menu while
casting: Dualen records and mutes that one instead.

The screen is mirrored with sound, using the same protocol as Chrome's "Cast
screen", so the TV is a fraction of a second behind the PC.

If a TV refuses mirroring, Dualen falls back to the TV's media player (HLS),
which lags by several seconds. The menu then says **delayed mode**.

Mirroring relies on a protocol Google does not document for third-party apps,
so a TV update could change its behaviour. It has been tried on one Xiaomi
Android TV box.

## Platform differences

| | Windows | Ubuntu | macOS |
|---|---|---|---|
| State | Tested with a real TV | Tested in a container, not yet with a TV or a real desktop | Not built by CI; never run |
| Screen capture | Graphics Capture | X11: `x11grab`. Wayland: the system asks which screen to share, and the pointer is not shown | ScreenCaptureKit (asks for Screen Recording permission) |
| Sound | What the default output plays | Redirected to a temporary "Dualen" output while casting | Core Audio tap (asks for permission) |

On every system the TV and computer must be on the same network. Delayed mode
also needs the firewall to allow inbound connections on port 8090.

On GNOME, tray icons need the AppIndicator extension, which Ubuntu enables by
default.

## Building

Needs Rust ([rustup.rs](https://rustup.rs)).

- **Windows:** the Visual Studio C++ build tools. Put `ffmpeg.exe` and `LICENSE`
  from `ffmpeg-release-essentials.zip` ([gyan.dev](https://www.gyan.dev/ffmpeg/builds/))
  into `ffmpeg\`; the build copies them next to the executable. The installer
  is `packaging\windows\dualen.iss` (Inno Setup).
- **Ubuntu:** the `apt-get install` line in
  [the workflow](.github/workflows/release.yml) lists the libraries. Package
  with `cargo deb`.
- **macOS:** `cargo build --release`, then
  `packaging/macos/bundle.sh <version> <arm64|amd64>`.

`dualen --self-test` checks capture and the encoders without a TV.

The ffmpeg builds shipped in the installers are GPL-licensed; check the license
terms before redistributing them.

## Releasing

Set `version` in `Cargo.toml`, commit, then push a matching tag:

```bash
git tag v0.1.0
git push origin v0.1.0
```

GitHub Actions builds the Windows and Ubuntu installers and publishes them as a
release. Pull requests and manual runs build them without publishing.

## Options

```powershell
# Add a TV that is not discovered automatically
dualen.exe --tv-ip 192.168.1.42

# Run in the terminal instead of the tray (Ctrl+C stops)
dualen.exe --cli
dualen.exe --cli --display 2

# Keep the PC's speakers on while casting
dualen.exe --keep-pc-audio

# Picture or sound stutters: let the TV buffer longer (default 200 ms)
dualen.exe --delay-ms 400

# Force delayed mode
dualen.exe --hls

# Allow a larger picture than the default 1920x1080 (4K TVs)
dualen.exe --width 3840 --height 2160
```

`--help` lists everything.

On Windows the program has no console of its own, so a terminal does not wait
for it. With `--cli`, start it like this:

```powershell
Start-Process .\dualen.exe -ArgumentList '--cli' -NoNewWindow -Wait
```

## Troubleshooting

The tray app logs to `%TEMP%\dualen.log` (**Open log** in the menu).

- **No TVs found**: check that both are on the same network (not a guest
  network that isolates clients), or use `--tv-ip`.
- **TV shows a spinner forever in delayed mode**: usually the firewall blocking
  the TV from reaching the PC's port.
- **Choppy video or crackling sound**: try `--delay-ms 400`, then `--fps 20`.
- **No sound**: the default Windows playback device is what gets captured.
