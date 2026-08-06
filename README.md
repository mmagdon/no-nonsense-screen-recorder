# NNSR - No Nonsense Screen Recorder

A screen recorder for Windows that records your screen to a file. That is it.

Some of the most common advice on Reddit or the rest of the internet for the
best way to record your screen on a windows machine in 2026 is "just use OBS".
But OBS is primarily a livestreaming tool that happens to be able to record. 
I mostly made this out of frustration that a simpler tool didn't exist.

![The NNSR window](docs/screenshot.png)

## What it does

- Records a **display**, a single **window**, or a **dragged rectangle**
- **System audio** and **microphone**, switchable independently
- H.264 or HEVC into MP4, choose your bitrate
- A **global hotkey** that works while the window is minimized
- Remembers your settings in a JSON file in appdata

No scenes. No plugins. No account. No telemetry. No installer.

## Building

Needs [Rust](https://rustup.rs/) and Windows 10 version 1803 or newer.
Windows 11 is recommended, where the capture API behaves best.
I tested it once on a random W10 machine and it worked. That is the extent of non-W11 testing I did.

```bash
cargo build --release
```

The result is a single self-contained `target/release/nnsr.exe`. 

## Settings

Everything lives on the one screen, so this table is really just a reference
for the two that are not self-explanatory.

| Setting | Notes |
| --- | --- |
| Source | Display, a window, or a region of your primary display |
| Frame rate | capped, not exactly guaranteed. See below. |
| Codec | H.264 is more compatible. HEVC gives smaller files |
| Quality | Bitrate in Mbps, and the only control over file size |
| Hotkey | Anything like `F9` or `Ctrl+Shift+R` |
| Output | Folder, plus a filename template using `{date}` and `{time}` |

Settings are stored at `%APPDATA%\NNSR\config.json`.

## Known limitations/gotchas

- **MP4 only.** If NNSR is killed mid-recording, the file won't be playable.
  Stopping normally, including closing the window, finalizes it correctly.
  I don't want to overengineer logic for edge cases like the process being
  killed or the computer shutting down unexpectedly.
- **No downscaling.** Recording always happens at the source's own resolution.
  The encoder can crop but not scale, and a "50%" setting that silently
  recorded the top-left quarter of your screen would be worse than no setting
  at all. Use the bitrate slider to control file size. I may add this at some point.
- **Region select covers the primary display only.** Was not happy with some of the
  buggy behavior and glitching I was seeing with other displays, will circle back if
  I or others ever want this.
- **No game capture hook and no FPS overlay.** Those need code injection, not what I
  looking to do. If you have a need for either of these, use a different tool or run
  your game windowed or borderless.

## Frame rate gotchas

This is the part I am still learning and grasping myself. My understanding is Windows
only hands over a frame when something on screen actually changes, but
the encoder writes a strictly constant frame rate. Left alone, that combination
turns a quiet ten seconds into three seconds of fast-forward and the
audio goes out of sync. My solution is NNSR paces the output against the clock
instead. It repeats the most recent frame to fill any gap and drops frames that
arrive faster than your chosen rate. So a recording's length always matches the
time you spent recording it, and the frame rate you pick is an upper bound on how
much motion gets captured. I don't know how other screen recording tools or even
Windows's own Snipping tool gets around this. 

## Testing

Full disclosure: I generally rely on AI-assisted workflows for anything testing related nowadays. 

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
