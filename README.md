# NNSR - No Nonsense Screen Recorder

[![Latest release](https://img.shields.io/github/v/release/mmagdon/no-nonsense-screen-recorder)](https://github.com/mmagdon/no-nonsense-screen-recorder/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A screen recorder for Windows that records your screen to a file. That is it.

Some of the most common advice on Reddit or the rest of the internet for the
best way to record your screen on a Windows machine in 2026 is "just use OBS".
But OBS is primarily a livestreaming tool that happens to be able to record.
I mostly made this out of frustration that a simpler tool didn't exist. Also
I wanted to learn Rust lol

![The NNSR window](docs/screenshot.png)

## Download

[**Grab `nnsr.exe` from the latest release.**][latest] 

[latest]: https://github.com/mmagdon/no-nonsense-screen-recorder/releases/latest

No plans at this time to buy a codesigning cert for something free, so the first run
gets you **"Windows protected your PC"** from SmartScreen. Click *More info*, then
*Run anyway*. 

## What it does

- Records a **display**, a single **window**, or a **dragged rectangle**
- **System audio** and **microphone**, switchable independently
- H.264 or HEVC into MP4, choose your bitrate
- A **global hotkey** that works while the window is minimized
- Remembers your settings in a JSON file in appdata

## Building

Needs [Rust](https://rustup.rs/) 1.95 or newer.

```bash
cargo build --release
```

The result is a single self-contained `target/release/nnsr.exe`.

## Windows versions

Recording needs the Windows Graphics Capture API, which means Windows 10
version 1803 or newer. Three of the knobs on top of it arrived later, and NNSR
asks Windows which ones it has rather than assuming:

| Feature | Needs |
| --- | --- |
| Recording at all | Windows 10 1803 |
| Cursor on/off | Windows 10 2004 |
| Capture border on/off | Windows 11 |
| Frame rate ceiling | Windows 11 24H2 |

if it can't do a feature, NNSR falls back to whatever Windows does by default
and greys out that checkbox. Recording should still work. 

I develop and aim for Windows 11 but I did test this once on a random Windows 10 machine. That is
the extent of my non-W11 testing.

## Settings

| Setting | Notes |
| --- | --- |
| Source | Display, a window, or a region of your primary display |
| Frame rate | A ceiling, not a guarantee. See below |
| Codec | H.264 is more compatible. HEVC gives smaller files |
| Quality | Bitrate in Mbps, and the only control over file size |
| Hotkey | Anything like `F9` or `Ctrl+Shift+R` |
| Output | Folder, plus a filename template using `{date}` and `{time}` |

Settings are stored at `%APPDATA%\NNSR\config.json`.

## Known limitations/gotchas

- **MP4 only.** If NNSR is killed mid-recording, the file won't be playable.
  Stopping normally, including closing the window, finalises it correctly.
  I don't want to over-engineer logic for edge cases like the process being
  killed or the computer shutting down unexpectedly.
- **No downscaling.** Recording always happens at the source's own resolution.
  The encoder can crop but not scale, and a "50%" setting that silently
  recorded the top-left quarter of your screen would be worse than no setting
  at all. Use the bitrate slider to control file size. I may work on this at some point.
- **Region select covers the primary display only.** I was not happy with the
  buggy behaviour and glitching I saw on other displays. Will circle back if I
  or anyone else ends up wanting it.
- **No game capture hook and no FPS overlay.** Those need code injection, which is
  not what I was looking to do. If you need either, use a different tool, or run
  your game windowed or borderless.

## Frame rate gotchas

This is the part I am still learning and grasping myself. My understanding is Windows
only hands over a frame when something on screen actually changes, but
the encoder writes a strictly constant frame rate. Left alone, that combination
turns a quiet ten seconds into three seconds of fast-forward and the
audio goes out of sync. So NNSR paces the output against the clock instead. It
repeats the most recent frame to fill any gap and drops frames that arrive
faster than your chosen rate. A recording's length always matches the time you
spent recording it, and the frame rate you pick is an upper bound on how much
motion gets captured rather than a promise. I don't know how other screen
recorders, or Windows's own Snipping Tool, get around this.

## Testing

```bash
cargo test
```

The fast tests cover things that are easy to get silently wrong and impossible
to eyeball: that a filename template cannot escape the output folder, that a
hand-edited config cannot overflow the crop maths, and that summing two loud
audio sources saturates instead of wrapping round to a screech.

The tests that drive real capture hardware are marked `#[ignore]`, because they
need an interactive desktop session and take a few seconds each:

```bash
cargo test -- --ignored --nocapture
```

They check that the MP4 is finalised with a `moov` atom, that an audio track
really made it into the container, and that a cropped region comes out the
right way up.

There is no CI. `clippy` runs at `pedantic` with `unwrap`, `expect` and `panic`
denied outside tests, and `cargo deny` covers advisories and licences, but both
are run locally before a commit rather than by a robot.

## How this was built

I have a "hybrid" AI coding workflow that I have been using for all projects. I read all lines of code
and am comfortable with the Rust that was generated but with this being a free tool, use at your
own risk. Feel free to scrutinize my source code if you want to help me learn :)

## License

MIT. See [LICENSE](LICENSE).
