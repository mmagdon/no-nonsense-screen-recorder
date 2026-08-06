//! Recording lifecycle.
//!
//! The encoder deliberately lives out here rather than inside the capture
//! handler. `CaptureControl::stop` sets a halt flag and posts `WM_QUIT` to the
//! capture thread; it does *not* call `on_closed`. A handler-owned encoder
//! would therefore be dropped without `finish()` ever running, and every
//! recording would be an unfinalised, unplayable MP4. Owning it here makes
//! finalisation an explicit, checked step on the stop path.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
    VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::audio::{self, Audio};
use crate::config::{Codec, Config, Region};

type Shared<T> = Arc<Mutex<T>>;

/// A poisoned lock must never stop us finalising the file, which is the only
/// thing standing between the user and a corrupt recording.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What to record. Both variants are `Copy + Send` handles, so the UI can hold
/// them in its enumerated lists and hand one over at record time.
#[derive(Clone, Copy, Debug)]
pub enum Source {
    Screen(Monitor),
    Window(Window),
    /// A rectangle of the primary display. Recorded by capturing the whole
    /// display and cropping, which is the only option available: the Graphics
    /// Capture API has no notion of a sub-rectangle.
    Region(Monitor, Region),
}

/// Whether this build of Windows honours the two capture checkboxes.
///
/// Both are properties on `GraphicsCaptureSession` that arrived in later
/// Windows releases. The UI greys out whichever is missing, which is the only
/// reason this is a struct rather than two calls at the point of use: probing
/// is a COM metadata lookup, and the answer cannot change while the app runs.
#[derive(Clone, Copy, Debug)]
pub struct Supported {
    pub cursor: bool,
    pub border: bool,
}

impl Supported {
    pub fn probe() -> Self {
        Self {
            cursor: GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false),
            border: GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false),
        }
    }
}

// -- capture handler ---------------------------------------------------------

/// Everything the handler needs to build the encoder once the first frame
/// reveals the true capture dimensions.
struct Job {
    encoder: Shared<Option<VideoEncoder>>,
    error: Shared<Option<String>>,
    path: PathBuf,
    fps: u32,
    codec: Codec,
    bitrate: u32,
    /// `None` inside means the encoder is built with audio switched off.
    /// Shared with the recorder, which drains the tail after capture stops.
    audio: Shared<Option<Audio>>,
    /// `Some` puts the recording on the CPU crop path.
    region: Option<Region>,
}

struct Handler {
    job: Job,
    /// Set on the first frame, so the video clock and the audio clock share an
    /// origin.
    started: Option<Instant>,
    /// Frames handed to the encoder so far. Compared against wall clock to keep
    /// the constant-rate output honest; see `encode`.
    submitted: u64,
}

/// Most frames a single arrival may be repeated into, so that recovering from a
/// long stall cannot produce a burst of thousands of encoder submissions.
const MAX_CATCHUP: u64 = 120;

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Job;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            job: ctx.flags,
            started: None,
            submitted: 0,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if let Err(message) = self.encode(frame) {
            *lock(&self.job.error) = Some(message);
            control.stop();
        }
        // Errors are reported through the shared slot rather than returned, so
        // that stopping always runs the normal finalisation path.
        Ok(())
    }

    /// Fires when the captured window or display goes away. The recording is
    /// over, but the file still needs finalising, which `Recorder::stop` does.
    fn on_closed(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl Handler {
    fn encode(&mut self, frame: &mut Frame) -> Result<(), String> {
        // A region shrinks the output to the crop; everything else records the
        // source at its own size.
        let region = self
            .job
            .region
            .map(|r| {
                r.clamped_to(frame.width(), frame.height())
                    .ok_or_else(|| "The selected region is outside the display.".to_owned())
            })
            .transpose()?;
        let (width, height) = region.map_or((frame.width(), frame.height()), |r| (r.w, r.h));

        let mut guard = lock(&self.job.encoder);
        if guard.is_none() {
            *guard = Some(build_encoder(&self.job, width, height)?);
        }
        let Some(encoder) = guard.as_mut() else {
            return Err("The encoder disappeared mid-recording.".to_owned());
        };

        // Audio rides along with the video frames rather than on its own
        // schedule, so the two streams cannot be submitted out of order.
        let pcm = lock(&self.job.audio)
            .as_mut()
            .map(Audio::drain)
            .unwrap_or_default();

        // Audio always goes in, even on frames where no video is submitted, so
        // the soundtrack never develops holes.
        if !pcm.is_empty() {
            encoder
                .send_audio_buffer(&pcm, 0)
                .map_err(|e| format!("Recording stopped: {e}"))?;
        }

        // The encoder writes a strictly constant frame rate: it stamps whatever
        // it is handed at 1/fps intervals and ignores the timestamps we pass.
        // The Graphics Capture API, meanwhile, only delivers a frame when
        // something changes. Left alone, a quiet ten seconds would become three
        // seconds of fast-forward with the audio sliding out of sync.
        //
        // So pace against the clock instead: repeat the newest frame to fill
        // any slots that have gone by, and drop it when frames arrive faster
        // than the target rate. Repeats are GPU-side blits, not readbacks.
        let started = *self.started.get_or_insert_with(Instant::now);
        let elapsed = started.elapsed().as_secs_f64();
        let slots_due = (elapsed * f64::from(self.job.fps)).ceil() as u64 + 1;
        let repeats = slots_due.saturating_sub(self.submitted).min(MAX_CATCHUP);
        if repeats == 0 {
            return Ok(());
        }
        self.submitted += repeats;

        // Crop once, then submit that same buffer for every slot it covers.
        let cropped = region.map(|r| crop_bottom_up(frame, r)).transpose()?;
        for _ in 0..repeats {
            match &cropped {
                Some(bytes) => encoder.send_frame_buffer(bytes, 0),
                None => encoder.send_frame(frame),
            }
            .map_err(|e| format!("Recording stopped: {e}"))?;
        }
        Ok(())
    }
}

/// Copy `region` out of the frame, bottom row first.
///
/// `send_frame_buffer` hands the bytes to Windows as a bottom-up BGRA bitmap
/// while the captured texture is top-down, so the rows are emitted in reverse.
/// Reading row by row also drops the texture's row padding for free, which is
/// why `as_nopadding_buffer` is not needed here.
fn crop_bottom_up(frame: &mut Frame, region: Region) -> Result<Vec<u8>, String> {
    let mut buffer = frame
        .buffer_crop(region.x, region.y, region.x + region.w, region.y + region.h)
        .map_err(|e| format!("Could not crop the frame: {e}"))?;

    let pitch = buffer.row_pitch() as usize;
    let height = buffer.height() as usize;
    let row_bytes = buffer.width() as usize * 4;
    let raw = buffer.as_raw_buffer();

    let mut out = Vec::with_capacity(row_bytes * height);
    for row in (0..height).rev() {
        let start = row * pitch;
        let Some(bytes) = raw.get(start..start + row_bytes) else {
            return Err("Frame buffer was shorter than its own dimensions.".to_owned());
        };
        out.extend_from_slice(bytes);
    }
    Ok(out)
}

/// Built lazily, on the first frame, for two reasons: a window's capture size
/// is not known until it arrives, and the encoder *crops* rather than scales
/// (it blits with `CopySubresourceRegion`), so a mismatched size would silently
/// throw away the right and bottom edges of the picture.
fn build_encoder(job: &Job, frame_w: u32, frame_h: u32) -> Result<VideoEncoder, String> {
    // Rounded down to even: H.264 and HEVC are 4:2:0, which cannot represent an
    // odd width or height. Costs at most one pixel off an oddly sized window.
    let (width, height) = (frame_w & !1, frame_h & !1);
    if width == 0 || height == 0 {
        return Err("The capture source has no visible area.".to_owned());
    }

    let video = VideoSettingsBuilder::new(width, height)
        .sub_type(match job.codec {
            Codec::H264 => VideoSettingsSubType::H264,
            Codec::Hevc => VideoSettingsSubType::HEVC,
        })
        .bitrate(job.bitrate)
        .frame_rate(job.fps);

    // Must match what `Audio::drain` produces, since the encoder reads the
    // buffer as raw PCM in exactly this layout before transcoding it to AAC.
    let audio = AudioSettingsBuilder::default()
        .sample_rate(audio::SAMPLE_RATE)
        .channel_count(audio::CHANNELS)
        .bit_per_sample(audio::BITS)
        .disabled(lock(&job.audio).is_none());

    VideoEncoder::new(video, audio, ContainerSettingsBuilder::default(), &job.path)
        .map_err(|e| format!("Could not start the encoder: {e}"))
}

// -- screenshot --------------------------------------------------------------

/// One frame of a monitor: tightly packed BGRA rows, top-down.
pub struct Screenshot {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Debug for Screenshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Screenshot")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Grabs the first frame, hands it back through the channel, and stops.
struct ShotHandler {
    tx: std::sync::mpsc::Sender<Result<Screenshot, String>>,
}

impl GraphicsCaptureApiHandler for ShotHandler {
    type Flags = std::sync::mpsc::Sender<Result<Screenshot, String>>;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { tx: ctx.flags })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let _ = self.tx.send(copy_frame(frame));
        control.stop();
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Copy the frame out row by row, dropping the texture's row padding.
fn copy_frame(frame: &mut Frame) -> Result<Screenshot, String> {
    let mut buffer = frame
        .buffer()
        .map_err(|e| format!("Could not read the frame: {e}"))?;
    let (width, height) = (buffer.width(), buffer.height());
    let pitch = buffer.row_pitch() as usize;
    let row_bytes = width as usize * 4;
    let raw = buffer.as_raw_buffer();

    let mut bgra = Vec::with_capacity(row_bytes * height as usize);
    for row in 0..height as usize {
        let start = row * pitch;
        let Some(bytes) = raw.get(start..start + row_bytes) else {
            return Err("Frame buffer was shorter than its own dimensions.".to_owned());
        };
        bgra.extend_from_slice(bytes);
    }
    Ok(Screenshot {
        bgra,
        width,
        height,
    })
}

/// A single still of `monitor`, for the region picker's backdrop. Blocks for
/// one frame, typically well under a tenth of a second.
pub fn screenshot(monitor: Monitor) -> Result<Screenshot, String> {
    let supported = Supported::probe();
    let cursor = if supported.cursor {
        CursorCaptureSettings::WithoutCursor
    } else {
        CursorCaptureSettings::Default
    };
    let border = if supported.border {
        DrawBorderSettings::WithoutBorder
    } else {
        DrawBorderSettings::Default
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let settings = Settings::new(
        monitor,
        cursor,
        border,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        tx,
    );
    let control = ShotHandler::start_free_threaded(settings)
        .map_err(|e| format!("Could not capture the display: {e}"))?;

    // The display always has at least one frame to give; a long silence means
    // capture is broken, not busy.
    let shot = rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|_| "The display produced no frame.".to_owned())?;
    let _ = control.stop();
    shot
}

// -- recorder ----------------------------------------------------------------

pub struct Recorder {
    control: Option<CaptureControl<Handler, String>>,
    encoder: Shared<Option<VideoEncoder>>,
    audio: Shared<Option<Audio>>,
    error: Shared<Option<String>>,
    pub path: PathBuf,
    started: Instant,
}

// Neither the capture control nor the encoder is `Debug`; the useful state is
// where it is writing and for how long.
impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("path", &self.path)
            .field("elapsed", &self.started.elapsed())
            .finish_non_exhaustive()
    }
}

impl Recorder {
    pub fn start(cfg: &Config, source: Source) -> Result<Self, String> {
        let path = cfg.output_path();
        let dir = path.parent().ok_or("Output folder is not a valid path.")?;
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;

        // Opened before the capture starts: a missing microphone should fail
        // the whole take up front, not halfway through a silent recording.
        let audio = Arc::new(Mutex::new(Audio::start(cfg.system_audio, cfg.microphone)?));

        let encoder: Shared<Option<VideoEncoder>> = Arc::new(Mutex::new(None));
        let error: Shared<Option<String>> = Arc::new(Mutex::new(None));
        let job = Job {
            encoder: Arc::clone(&encoder),
            error: Arc::clone(&error),
            path: path.clone(),
            fps: cfg.fps,
            codec: cfg.codec,
            bitrate: cfg.bitrate_bps(),
            audio: Arc::clone(&audio),
            region: match source {
                Source::Region(_, region) => Some(region),
                _ => None,
            },
        };

        let control = match source {
            Source::Screen(m) | Source::Region(m, _) => spawn(m, job, cfg),
            Source::Window(w) => spawn(w, job, cfg),
        }?;

        Ok(Self {
            control: Some(control),
            encoder,
            audio,
            error,
            path,
            started: Instant::now(),
        })
    }

    /// Set when the capture thread has ended on its own: the encoder failed, or
    /// the captured window was closed.
    pub fn ended(&self) -> bool {
        lock(&self.error).is_some()
            || self
                .control
                .as_ref()
                .is_some_and(CaptureControl::is_finished)
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Read off the filesystem rather than counted in the encoder: it is the
    /// number the user actually cares about, and costs one stat per repaint.
    pub fn size_bytes(&self) -> u64 {
        std::fs::metadata(&self.path).map_or(0, |m| m.len())
    }

    /// Stops capturing and finalises the file. Consuming `self` means a
    /// recording cannot be left half-stopped.
    pub fn stop(mut self) -> Result<PathBuf, String> {
        let result = self.finalize();
        // Already stopped; stop the destructor from trying again.
        self.control = None;
        result
    }

    /// Backstop for the app being closed mid-recording. Without this the file
    /// on disk would be unplayable.
    fn finalize(&mut self) -> Result<PathBuf, String> {
        if let Some(control) = self.control.take() {
            control
                .stop()
                .map_err(|e| format!("Capture did not stop: {e}"))?;
        }
        // Only now that the capture thread has joined is it safe to take the
        // encoder and the audio out from under it.
        let mut encoder = lock(&self.encoder).take();

        // The encoder's own shutdown swallows roughly the last half second of
        // audio: `finish` does not fully flush its transcode pipeline. Send the
        // samples still owed, then a second of silence on top, so what the
        // flush drops is padding rather than the user's sound. Dropping `audio`
        // here also joins its capture threads.
        if let (Some(enc), Some(mut audio)) = (encoder.as_mut(), lock(&self.audio).take()) {
            let mut tail = audio.drain();
            tail.resize(tail.len() + audio::SECOND_OF_SILENCE, 0);
            // Best effort: a failed pad still leaves a finalisable file.
            let _ = enc.send_audio_buffer(&tail, 0);
        }

        // A capture error is the more useful thing to report, so it wins over a
        // finalisation error, but the file gets finalised either way.
        let captured = lock(&self.error).take();
        let finished = encoder
            .ok_or_else(|| "No frames were captured.".to_owned())
            .and_then(|e| {
                e.finish()
                    .map_err(|e| format!("Could not finish the file: {e}"))
            });

        match (captured, finished) {
            (Some(problem), _) | (None, Err(problem)) => Err(problem),
            (None, Ok(())) => Ok(self.path.clone()),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.finalize();
    }
}

fn spawn<T>(item: T, job: Job, cfg: &Config) -> Result<CaptureControl<Handler, String>, String>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    // Cursor, border, and update interval are optional properties on
    // `GraphicsCaptureSession`, each gated on a different Windows build.
    // windows-capture probes for them and *refuses to start* rather than
    // ignoring a value the OS cannot honour, so ask first and fall back to
    // `Default` where the property is missing. A border we cannot hide beats no
    // recording at all.
    let supported = Supported::probe();
    let cursor = match (supported.cursor, cfg.cursor) {
        (false, _) => CursorCaptureSettings::Default,
        (true, true) => CursorCaptureSettings::WithCursor,
        (true, false) => CursorCaptureSettings::WithoutCursor,
    };
    let border = match (supported.border, cfg.border) {
        (false, _) => DrawBorderSettings::Default,
        (true, true) => DrawBorderSettings::WithBorder,
        (true, false) => DrawBorderSettings::WithoutBorder,
    };
    // A frame rate *ceiling*: it stops a 165 Hz display flooding a 30 fps
    // recording. There is no matching floor, which is why `Handler::encode`
    // paces the output against the clock instead. Losing the ceiling on an older
    // build costs CPU, not correctness: `encode` drops the surplus frames anyway.
    let interval = if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
        MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(
            1.0 / f64::from(cfg.fps.max(1)),
        ))
    } else {
        MinimumUpdateIntervalSettings::Default
    };

    let settings = Settings::new(
        item,
        cursor,
        border,
        SecondaryWindowSettings::Default,
        interval,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        job,
    );

    Handler::start_free_threaded(settings).map_err(|e| format!("Could not start capture: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exercises the whole pipeline against the real desktop: capture, encode,
    /// and above all *finalise*. Ignored by default because it needs an
    /// interactive session and takes a few seconds.
    ///
    /// Run with: `cargo test -- --ignored --nocapture`
    fn record_for_three_seconds(name: &str, system_audio: bool, microphone: bool) -> Vec<u8> {
        let cfg = Config {
            output_dir: std::env::temp_dir().join("nnsr-selftest"),
            filename: name.to_owned(),
            fps: 30,
            system_audio,
            microphone,
            ..Config::default()
        };
        let monitor = Monitor::primary().expect("a primary monitor");

        let recorder = Recorder::start(&cfg, Source::Screen(monitor)).expect("capture starts");
        std::thread::sleep(Duration::from_secs(
            std::env::var("NNSR_TEST_SECONDS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(3),
        ));
        let path = recorder.stop().expect("recording finalises");

        let bytes = std::fs::read(&path).expect("output file exists");
        println!("{} -> {} bytes", path.display(), bytes.len());
        if std::env::var_os("NNSR_TEST_KEEP").is_none() {
            std::fs::remove_file(&path).ok();
        }
        bytes
    }

    fn assert_playable(bytes: &[u8]) {
        // An MP4 opens with a `ftyp` box at offset 4.
        assert_eq!(&bytes[4..8], b"ftyp", "not an MP4");
        // `moov` is written when the file is closed out. Its absence is exactly
        // the failure this module's design exists to prevent: a recording that
        // no player will open.
        assert!(
            bytes.windows(4).any(|w| w == b"moov"),
            "no moov atom: the file was never finalised ({} bytes)",
            bytes.len()
        );
    }

    #[test]
    #[ignore = "captures one real frame of the primary display"]
    fn screenshots_the_primary_display() {
        let monitor = Monitor::primary().expect("a primary monitor");
        let (w, h) = (
            monitor.width().expect("width"),
            monitor.height().expect("height"),
        );
        let shot = screenshot(monitor).expect("screenshot succeeds");
        assert_eq!((shot.width, shot.height), (w, h));
        assert_eq!(shot.bgra.len(), w as usize * h as usize * 4);
    }

    #[test]
    #[ignore = "records the real screen for 3 seconds"]
    fn records_a_playable_mp4() {
        assert_playable(&record_for_three_seconds("smoke-video", false, false));
    }

    /// Leaves the file behind on purpose: the crop path is the one place where
    /// row order cannot be settled by reading the API, so the output has to be
    /// looked at. Compare the frame against the top-left of your screen.
    #[test]
    #[ignore = "writes a region recording for manual inspection"]
    fn records_a_region_the_right_way_up() {
        let cfg = Config {
            output_dir: std::env::temp_dir().join("nnsr-selftest"),
            filename: "region".to_owned(),
            fps: 30,
            system_audio: false,
            ..Config::default()
        };
        let monitor = Monitor::primary().expect("a primary monitor");
        let region = Region {
            x: 0,
            y: 0,
            w: 640,
            h: 360,
        };

        let recorder =
            Recorder::start(&cfg, Source::Region(monitor, region)).expect("capture starts");
        std::thread::sleep(Duration::from_secs(2));
        let path = recorder.stop().expect("recording finalises");

        let bytes = std::fs::read(&path).expect("output file exists");
        assert_playable(&bytes);
        println!("REGION OUTPUT: {}", path.display());
    }

    #[test]
    #[ignore = "records the real screen and system audio for 3 seconds"]
    fn records_system_audio_into_the_same_file() {
        let bytes = record_for_three_seconds("smoke-audio", true, false);
        assert_playable(&bytes);
        // `mp4a` is the AAC sample-entry fourcc: proof that a second, audio
        // track made it into the container, not just video.
        assert!(
            bytes.windows(4).any(|w| w == b"mp4a"),
            "no audio track in the recording"
        );
    }
}
