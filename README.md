# NNSR — No Nonsense Screen Recorder

[![CI](https://github.com/mmagdon/no-nonsense-screen-recorder/actions/workflows/ci.yml/badge.svg)](https://github.com/mmagdon/no-nonsense-screen-recorder/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/mmagdon/no-nonsense-screen-recorder)](https://github.com/mmagdon/no-nonsense-screen-recorder/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A screen recorder for Windows that records your screen to a file. That is it.

Some of the most common advice on Reddit or the rest of the internet for the
best way to record your screen on a Windows machine in 2026 is "just use OBS".
But OBS is primarily a livestreaming tool that happens to be able to record.
I mostly made this out of frustration that a simpler tool didn't exist.

![The NNSR window](docs/screenshot.png)

## Download

[**Grab `nnsr.exe` from the latest release.**][latest] One file. Nothing to
install. Put it wherever you like and double-click it.

[latest]: https://github.com/mmagdon/no-nonsense-screen-recorder/releases/latest

The binary is not code-signed, so the first run gets you **"Windows protected
your PC"** from SmartScreen. Click *More info*, then *Run anyway*. Signing
certificates cost a few hundred pounds a year and I am not paying that for a
free tool. If you would rather not take my word for it, every release is built
by GitHub Actions and carries a [build attestation][attest] tying the exe to
the exact commit it came from, plus a `.sha256` file to check the download
against:

```bash
gh attestation verify nnsr.exe --repo mmagdon/no-nonsense-screen-recorder
```

[attest]: https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations

Or build it yourself. See below.

## What it does

- Records a **display**, a single **window**, or a **dragged rectangle**
- **System audio** and **microphone**, switchable independently
- H.264 or HEVC into MP4, choose your bitrate
- A **global hotkey** that works while the window is minimised
- Remembers your settings in a JSON file in appdata

No scenes. No plugins. No account. No telemetry. No installer.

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

Where a knob is missing, NNSR falls back to whatever Windows does by default
and greys out that checkbox. Recording still works, and you never get a control
that accepts a click and quietly does nothing. Losing the frame rate ceiling
costs some CPU, not correctness: the surplus frames get dropped either way.

I develop on Windows 11 and tested once on a random Windows 10 machine. That is
the extent of my non-W11 testing, so the table above is what the API documents
rather than what I have personally sat in front of.

## Settings

Everything lives on the one screen, so this is a reference rather than
something you need to read first.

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
  at all. Use the bitrate slider to control file size. I may add this at some point.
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

CI runs the fast tests, `clippy` at `pedantic`, `rustfmt`, and `cargo deny` on
every push, pinned to the minimum supported Rust version.

## How this was built

I lean on AI-assisted workflows, and did so throughout this project. Read the
code before you trust it, same as you would with anything else you downloaded
from a stranger on the internet.

## License

MIT. See [LICENSE](LICENSE).
