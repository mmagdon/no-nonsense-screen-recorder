# NNSR — No Nonsense Screen Recorder

A screen recorder for Windows that records your screen to a file. That is the
whole feature list.

Everyone's advice for recording your screen is "just use OBS". But OBS is a
broadcasting desk that happens to be able to record. Before you get a file you
are dealing with scenes, sources, an audio mixer, profiles, and a streaming
service configuration. NNSR is the other thing: one window, every setting
visible at once, and a big red button. Fraps and HyperCam, in 2026.

![The NNSR window](docs/screenshot.png)

## What it does

- Records a **display**, a single **window**, or a **dragged rectangle**
- **System audio** and **microphone**, switchable independently
- H.264 or HEVC into MP4, with a bitrate you choose
- A **global hotkey** that works while the window is minimised
- Remembers your settings in plain JSON you can read and edit

No scenes. No plugins. No account. No telemetry. No installer.

## Building

Needs [Rust](https://rustup.rs/) and Windows 10 version 1803 or newer.
Windows 11 is recommended, where the capture API behaves best.

```bash
cargo build --release
```

The result is a single self-contained `target/release/nnsr.exe`. Copy it
wherever you like; there's nothing else to install and no runtime to ship
alongside it.

## Settings

Everything lives on the one screen, so this table is really just a reference
for the two that are not self-explanatory.

| Setting | Notes |
| --- | --- |
| Source | Display, a window, or a region of your primary display |
| Frame rate | A ceiling, not a promise. See below. |
| Codec | H.264 is compatible with everything; HEVC gives smaller files |
| Quality | Bitrate in Mbps, and the only control over file size |
| Hotkey | Anything like `F9` or `Ctrl+Shift+R` |
| Output | Folder, plus a filename template using `{date}` and `{time}` |

Settings are stored at `%APPDATA%\NNSR\config.json`.

## Known limits

These are deliberate, and worth knowing before you rely on the tool.

- **MP4 only.** If NNSR is killed mid-recording, the file won't be playable.
  Stopping normally, including closing the window, finalises it correctly.
- **No downscaling.** Recording always happens at the source's own resolution.
  The encoder can crop but not scale, and a "50%" setting that silently
  recorded the top-left quarter of your screen would be worse than no setting
  at all. Use the bitrate slider to control file size.
- **Region select covers the primary display only.**
- **No game capture hook and no FPS overlay.** Those need code injection, which
  is a large subsystem and reliably upsets antivirus software. Games running in
  borderless or windowed mode record fine as an ordinary window.

## Frame rate, honestly

Windows only hands over a frame when something on screen actually changes, but
the encoder writes a strictly constant frame rate. Left alone, that combination
turns a quiet ten seconds into three seconds of fast-forward and slides the
audio out of sync.

NNSR paces the output against the clock instead: it repeats the most recent
frame to fill any gap and drops frames that arrive faster than your chosen rate.
So a recording's length always matches the time you spent recording it, and the
frame rate you pick is an upper bound on how much motion gets captured.

## Testing

```bash
cargo test
```

The tests that drive real capture hardware are marked `#[ignore]` because they
need an interactive desktop session and take a few seconds each:

```bash
cargo test -- --ignored --nocapture
```

They check the things that are easy to get silently wrong: that the MP4 is
finalised with a `moov` atom, that an audio track is really in the container,
and that a cropped region comes out the right way up.

## Licence

MIT. See [LICENSE](LICENSE).
