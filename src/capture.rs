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
    /// A bounded CPU copy used once at shutdown to hold the final visual frame
    /// through a quiet tail where Windows delivers no more change events.
    video_tail: Shared<Option<VideoTail>>,
    error: Shared<Option<String>>,
    ended_at: Shared<Option<Instant>>,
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
    target_size: Option<(u32, u32)>,
}

struct VideoTail {
    pixels: Vec<u8>,
    cached_timestamp: i64,
    cached_at: Instant,
    latest_submitted_timestamp: i64,
    target_size: (u32, u32),
}

/// Four readbacks per second bounds the overhead while keeping a shutdown tail
/// visually close to the last frame even for a large window or display.
const VIDEO_TAIL_REFRESH: Duration = Duration::from_millis(250);

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Job;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            job: ctx.flags,
            target_size: None,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if let Err(message) = self.encode(frame) {
            *lock(&self.job.error) = Some(message);
            self.mark_ended();
            control.stop();
        }
        // Errors are reported through the shared slot rather than returned, so
        // that stopping always runs the normal finalisation path.
        Ok(())
    }

    /// Fires when the captured window or display goes away. The recording is
    /// over, but the file still needs finalising, which `Recorder::stop` does.
    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.mark_ended();
        Ok(())
    }
}

impl Handler {
    fn mark_ended(&self) {
        let mut ended_at = lock(&self.job.ended_at);
        if ended_at.is_none() {
            *ended_at = Some(Instant::now());
        }
    }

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
        let current_size = region.map_or((frame.width(), frame.height()), |r| (r.w, r.h));
        let target_size = *self
            .target_size
            .get_or_insert((current_size.0 & !1, current_size.1 & !1));

        let mut guard = lock(&self.job.encoder);
        if guard.is_none() {
            *guard = Some(build_encoder(&self.job, target_size.0, target_size.1)?);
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

        let timestamp = frame
            .timestamp()
            .map_err(|e| format!("Could not timestamp the frame: {e}"))?
            .Duration;

        // Preserve the capture timestamp on both encoder paths. In particular,
        // raw region buffers must not all be stamped zero: the encoder queues
        // owned copies on an unbounded channel, and Windows stops consuming a
        // stream whose timestamps never advance.
        let cropped = region
            .map(|r| frame_buffer_bottom_up(frame, r, target_size))
            .transpose()?;
        self.refresh_video_tail(frame, cropped.as_deref(), timestamp, target_size)?;
        let sent = match &cropped {
            Some(bytes) => encoder.send_frame_buffer(bytes, timestamp),
            None => encoder.send_frame(frame),
        };
        sent.map_err(|e| format!("Recording stopped: {e}"))?;
        self.mark_video_submitted(timestamp);
        Ok(())
    }

    fn refresh_video_tail(
        &self,
        frame: &mut Frame,
        cropped: Option<&[u8]>,
        timestamp: i64,
        target_size: (u32, u32),
    ) -> Result<(), String> {
        let cached_at = Instant::now();
        let (refresh, latest_submitted_timestamp) = {
            let tail = lock(&self.job.video_tail);
            (
                tail.as_ref()
                    .is_none_or(|tail| tail.cached_at.elapsed() >= VIDEO_TAIL_REFRESH),
                tail.as_ref()
                    .map_or(i64::MIN, |tail| tail.latest_submitted_timestamp),
            )
        };
        if !refresh {
            return Ok(());
        }

        let pixels = match cropped {
            Some(bytes) => bytes.to_vec(),
            None => frame_buffer_bottom_up(
                frame,
                Region {
                    x: 0,
                    y: 0,
                    w: frame.width(),
                    h: frame.height(),
                },
                target_size,
            )?,
        };
        *lock(&self.job.video_tail) = Some(VideoTail {
            pixels,
            cached_timestamp: timestamp,
            cached_at,
            latest_submitted_timestamp,
            target_size,
        });
        Ok(())
    }

    fn mark_video_submitted(&self, timestamp: i64) {
        if let Some(tail) = lock(&self.job.video_tail).as_mut() {
            tail.latest_submitted_timestamp = tail.latest_submitted_timestamp.max(timestamp);
        }
    }
}

/// Copy `region` into an exact-size bottom-up BGRA buffer.
///
/// The encoder size is fixed by the first frame, while a captured window may
/// resize later. Copy the overlap into the top-left and leave any right/bottom
/// remainder black, matching the encoder's DirectX padding path.
fn frame_buffer_bottom_up(
    frame: &mut Frame,
    region: Region,
    target_size: (u32, u32),
) -> Result<Vec<u8>, String> {
    let (target_width, target_height) = target_size;
    let copy_width = region.w.min(target_width);
    let copy_height = region.h.min(target_height);
    let mut buffer = frame
        .buffer_crop(
            region.x,
            region.y,
            region.x + copy_width,
            region.y + copy_height,
        )
        .map_err(|e| format!("Could not crop the frame: {e}"))?;

    let pitch = buffer.row_pitch() as usize;
    let raw = buffer.as_raw_buffer();
    pack_bottom_up(
        raw,
        pitch,
        (copy_width as usize, copy_height as usize),
        (target_width as usize, target_height as usize),
    )
}

fn pack_bottom_up(
    raw: &[u8],
    pitch: usize,
    copy_size: (usize, usize),
    target_size: (usize, usize),
) -> Result<Vec<u8>, String> {
    let (copy_width, copy_height) = copy_size;
    let (target_width, target_height) = target_size;
    let copy_row_bytes = copy_width * 4;
    let target_row_bytes = target_width * 4;
    let output_len = target_row_bytes
        .checked_mul(target_height)
        .ok_or_else(|| "The capture dimensions are too large.".to_owned())?;

    let mut out = vec![0; output_len];
    for row in 0..copy_height {
        let source_start = row * pitch;
        let Some(bytes) = raw.get(source_start..source_start + copy_row_bytes) else {
            return Err("Frame buffer was shorter than its own dimensions.".to_owned());
        };
        let destination_row = target_height - 1 - row;
        let destination_start = destination_row * target_row_bytes;
        let Some(destination) = out.get_mut(destination_start..destination_start + copy_row_bytes)
        else {
            return Err("The padded frame exceeded its target dimensions.".to_owned());
        };
        destination.copy_from_slice(bytes);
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
    let shot = rx.recv_timeout(Duration::from_secs(3)).ok();
    // CaptureControl has no Drop implementation. Stop on both success and
    // timeout or the temporary screenshot thread/session is detached forever.
    let stopped = control
        .stop()
        .map_err(|e| format!("Could not stop the screenshot capture: {e}"));

    match shot {
        // A frame in hand is the answer; a failure to shut the session down
        // afterwards is not something to throw a good screenshot away over.
        Some(shot) => shot,
        // No frame: whatever went wrong stopping explains more than a timeout.
        None => Err(stopped
            .err()
            .unwrap_or_else(|| "The display produced no frame.".to_owned())),
    }
}

// -- recorder ----------------------------------------------------------------

pub struct Recorder {
    control: Option<CaptureControl<Handler, String>>,
    encoder: Shared<Option<VideoEncoder>>,
    video_tail: Shared<Option<VideoTail>>,
    audio: Shared<Option<Audio>>,
    error: Shared<Option<String>>,
    ended_at: Shared<Option<Instant>>,
    fps: u32,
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
        let video_tail: Shared<Option<VideoTail>> = Arc::new(Mutex::new(None));
        let error: Shared<Option<String>> = Arc::new(Mutex::new(None));
        let ended_at: Shared<Option<Instant>> = Arc::new(Mutex::new(None));
        let job = Job {
            encoder: Arc::clone(&encoder),
            video_tail: Arc::clone(&video_tail),
            error: Arc::clone(&error),
            ended_at: Arc::clone(&ended_at),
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
            video_tail,
            audio,
            error,
            ended_at,
            fps: cfg.fps,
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
        // This is the user's stop point. Joining capture/encoder threads below
        // must not make the media timeline longer than the requested take.
        let requested_stop = Instant::now();
        // Reported at the end, never returned here: an early return would skip
        // `finish()` and leave exactly the unplayable file this module is
        // arranged to prevent. Taking the encoder from a thread that did not
        // stop is safe — the slot is behind a mutex, and a handler that finds
        // it empty says so rather than touching it.
        let stop_failure = self.control.take().and_then(|control| {
            control
                .stop()
                .err()
                .map(|e| format!("Capture did not stop: {e}"))
        });
        // The capture thread has joined (or been given up on); take the encoder
        // and the audio out from under it.
        let mut encoder = lock(&self.encoder).take();
        let stopped_at = lock(&self.ended_at)
            .take()
            .map_or(requested_stop, |ended_at| ended_at.min(requested_stop));

        // WGC is change-driven and can stop delivering frames for a static
        // window. Hold its last visual frame until the real stop time with one
        // timestamped sample; unlike the old repeat loop this is bounded to a
        // single buffer and cannot outrun the encoder queue.
        let video_tail = lock(&self.video_tail).take();
        let tail_result = match (encoder.as_mut(), video_tail.as_ref()) {
            (Some(enc), Some(tail)) => append_video_tail(enc, tail, stopped_at, self.fps),
            _ => Ok(()),
        };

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

        let captured = lock(&self.error).take();
        let finished = encoder
            .ok_or_else(|| "No frames were captured.".to_owned())
            .and_then(|e| {
                // Finish even when the tail sample failed, so the caller gets a
                // playable partial file alongside the useful error message.
                let finish = e
                    .finish()
                    .map_err(|e| format!("Could not finish the file: {e}"));
                tail_result.and(finish)
            });

        stop_outcome(captured, stop_failure, finished).map(|()| self.path.clone())
    }
}

/// Which of the stop path's errors to report. A capture error explains more
/// than a failed stop, which explains more than whatever finalisation then made
/// of the mess. The file gets finalised whichever one wins.
fn stop_outcome(
    captured: Option<String>,
    stop_failure: Option<String>,
    finished: Result<(), String>,
) -> Result<(), String> {
    match (captured.or(stop_failure), finished) {
        (Some(problem), _) | (None, Err(problem)) => Err(problem),
        (None, Ok(())) => Ok(()),
    }
}

fn append_video_tail(
    encoder: &mut VideoEncoder,
    tail: &VideoTail,
    stopped_at: Instant,
    fps: u32,
) -> Result<(), String> {
    let expected_len = (tail.target_size.0 as usize)
        .checked_mul(tail.target_size.1 as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "The cached frame dimensions are too large.".to_owned())?;
    if tail.pixels.len() != expected_len {
        return Err("The cached final frame has the wrong dimensions.".to_owned());
    }
    let Some(gap) = stopped_at.checked_duration_since(tail.cached_at) else {
        return Ok(());
    };
    let Some(timestamp) = tail_timestamp(
        tail.cached_timestamp,
        gap,
        tail.latest_submitted_timestamp,
        fps,
    ) else {
        return Ok(());
    };
    encoder
        .send_frame_buffer(&tail.pixels, timestamp)
        .map_err(|e| format!("Could not extend the final video frame: {e}"))
}

fn tail_timestamp(
    cached_timestamp: i64,
    gap: Duration,
    latest_submitted_timestamp: i64,
    fps: u32,
) -> Option<i64> {
    let ticks = i64::try_from(gap.as_nanos() / 100).unwrap_or(i64::MAX);
    let candidate = cached_timestamp.saturating_add(ticks);
    let frame_ticks = 10_000_000_i64 / i64::from(fps.max(1));
    (candidate > latest_submitted_timestamp.saturating_add(frame_ticks)).then_some(candidate)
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
    // recording. There is no matching floor; the single shutdown tail sample
    // above handles a source that stops changing. Losing this ceiling on an
    // older Windows build costs CPU, not correctness.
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
        let duration = movie_duration(bytes).expect("MP4 has a movie-header duration");
        assert!(
            duration >= Duration::from_secs(1),
            "recording has a zero/short duration: {duration:?}"
        );
    }

    /// Duration from the MP4 `mvhd` box. Merely finding `moov` is insufficient:
    /// the old region path produced a finalised-looking but zero-duration file.
    fn movie_duration(bytes: &[u8]) -> Option<Duration> {
        let type_offset = bytes.windows(4).position(|window| window == b"mvhd")?;
        let payload = bytes.get(type_offset + 4..)?;
        let version = *payload.first()?;
        let (timescale, duration) = match version {
            0 => (
                u64::from(read_u32(payload, 12)?),
                u64::from(read_u32(payload, 16)?),
            ),
            1 => (u64::from(read_u32(payload, 20)?), read_u64(payload, 24)?),
            _ => return None,
        };
        if timescale == 0 {
            return None;
        }
        Some(Duration::from_secs_f64(duration as f64 / timescale as f64))
    }

    fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
        Some(u32::from_be_bytes(
            bytes.get(offset..offset + 4)?.try_into().ok()?,
        ))
    }

    fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
        Some(u64::from_be_bytes(
            bytes.get(offset..offset + 8)?.try_into().ok()?,
        ))
    }

    #[test]
    fn video_tail_uses_the_capture_clocks_100ns_units() {
        assert_eq!(
            tail_timestamp(123, Duration::from_millis(10), 123, 30),
            None,
            "a sub-frame gap needs no duplicate sample"
        );
        assert_eq!(
            tail_timestamp(123, Duration::from_secs(2), 123, 30),
            Some(20_000_123)
        );
        assert_eq!(
            tail_timestamp(123, Duration::from_secs(2), 20_000_000, 30),
            None,
            "a late submitted frame must keep the tail monotonic"
        );
    }

    #[test]
    fn a_failed_stop_is_reported_but_never_hides_a_capture_error() {
        let stop = || Some("Capture did not stop: hung".to_owned());
        let finish = || Err("Could not finish the file: full disk".to_owned());
        assert_eq!(
            stop_outcome(Some("Recording stopped: gpu".to_owned()), stop(), finish()),
            Err("Recording stopped: gpu".to_owned())
        );
        assert_eq!(stop_outcome(None, stop(), Ok(())), Err(stop().unwrap()));
        assert_eq!(stop_outcome(None, stop(), finish()), Err(stop().unwrap()));
        assert_eq!(stop_outcome(None, None, finish()), finish());
        assert_eq!(stop_outcome(None, None, Ok(())), Ok(()));
    }

    #[test]
    fn raw_tail_is_bottom_up_and_padded_on_the_right_and_bottom() {
        // Two BGRA pixels per source row plus four bytes of GPU row padding.
        let raw = [
            1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 99, 9, 10, 11, 12, 13, 14, 15, 16, 99, 99, 99, 99,
        ];
        let packed = pack_bottom_up(&raw, 12, (2, 2), (4, 4)).expect("packing succeeds");
        let mut expected = vec![0; 4 * 4 * 4];
        // Bottom-up rows 0 and 1 are the black bottom padding. Source row 1
        // then row 0 occupy the left half of the remaining rows.
        expected[32..40].copy_from_slice(&raw[12..20]);
        expected[48..56].copy_from_slice(&raw[0..8]);
        assert_eq!(packed, expected);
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
