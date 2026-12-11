# ScreenRec

Dead-simple screen recorder for Windows 10/11. One small exe, no installer, no audio.

1. Run `ScreenRec.exe`. The screen freezes and dims.
2. **Drag** an area, **click** a window, or click empty desktop for the whole screen. `Esc` cancels.
3. Recording starts. Stop with the `■ Stop` pill, **Ctrl+Alt+R**, or by launching the exe again (pin it to the taskbar and it's a start/stop button).
4. The mp4 lands in `Videos\Recordings`, Explorer opens with it selected, and it's on the clipboard ready to paste.

60 fps H.264 via Windows' own encoder (Media Foundation), captured with Windows.Graphics.Capture, so windows record even when covered. The pill and region frame are hidden from the recording.

## Build

```
cargo build --release
```

Output: `target/release/ScreenRec.exe`. The icon is embedded if the Windows SDK's `rc.exe` is installed.

## Command line (for testing)

```
ScreenRec.exe --region x,y,w,h | --window "title" | --screen  [--seconds 5] [--fps 60] [--out file.mp4] [--hud]
ScreenRec.exe --stop
```
