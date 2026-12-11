# ScreenRec

Dead-simple screen recorder for Windows, macOS and Linux. One small program, no installer, no audio.

1. Launch it. The screen dims.
2. **Drag** an area, **click** a window, or click empty desktop (or press Enter) for the whole screen. `Esc` cancels.
3. Recording starts. Stop with the `■ Stop` pill, or by launching ScreenRec again (pin it to the taskbar/dock and it's a start/stop button).
4. The mp4 lands in your Videos (Movies on Mac) `Recordings` folder, the file manager opens with it selected, and it's on the clipboard.

Downloads are on the [Releases](https://github.com/dgerrells/screen-rec/releases) page.

## Windows 10/11

`ScreenRec.exe`. Also stops with **Ctrl+Alt+R**. Windows.Graphics.Capture + Media Foundation H.264, so windows record even when covered, and the pill and region frame are hidden from the recording.

## macOS 12.3+

Unzip `ScreenRec-macos.zip` and move `ScreenRec.app` to Applications. It isn't notarized, so the first time **right-click → Open**. macOS asks for **Screen Recording** permission on first use; allow it in System Settings → Privacy & Security, then launch again.

ScreenCaptureKit + the hardware H.264 encoder. The Stop pill floats below the recording and there's a `■ 0:00` item in the menu bar. Both are hidden from the recording. Launching the app again also stops.

## Linux

Unpack `ScreenRec-linux-x86_64.tar.gz` and run `ScreenRec` (optionally copy `screenrec.desktop` and `icon-256.png` into `~/.local/share/applications` / `~/.local/share/icons/screenrec.png`).

- **X11**: works as above, including clicking a window to record just it.
- **Wayland** (GNOME, KDE, …): the system screen-share dialog comes first. Choose a screen to then drag an area on it, or choose a window there to record that window. Needs PipeWire and xdg-desktop-portal (standard on current distros).

H.264 via OpenH264 (built in). On X11 the Stop pill can show up in the recording if it overlaps the area. Clipboard copy uses `wl-copy` or `xclip` if installed.

## Build

```
cargo build --release
```

- Windows: the icon is embedded if the Windows SDK's `rc.exe` is installed.
- macOS: `sh packaging/macos-bundle.sh` builds a universal `dist/ScreenRec.app`.
- Linux: needs `libpipewire-0.3-dev clang libxcb1-dev libxkbcommon-dev nasm` (Debian/Ubuntu names).

## Command line (for testing)

```
ScreenRec --region x,y,w,h | --window "title" | --screen  [--seconds 5] [--fps 60] [--out file.mp4] [--hud]
ScreenRec --stop
```
