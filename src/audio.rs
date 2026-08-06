//! System (loopback) and microphone capture, summed into one interleaved
//! 16-bit stream for the encoder.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use wasapi::{Direction, SampleType, StreamMode, WaveFormat};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
pub const BITS: u32 = 16;

/// One second of silence, in bytes of the PCM layout this module emits. Used to
/// pad the tail of a recording past the part the encoder's flush truncates.
pub const SECOND_OF_SILENCE: usize = (SAMPLE_RATE * CHANNELS * BITS / 8) as usize;

/// Ceiling on how much un-drained audio a source may hold (~2 s). Past this the
/// oldest samples go: falling behind should cost content, never synchronisation.
const MAX_QUEUED: usize = (SAMPLE_RATE * CHANNELS) as usize * 2;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The default output endpoint, opened for capture. Windows turns that
    /// combination into a loopback of everything the machine is playing.
    System,
    Microphone,
}

impl Kind {
    const fn label(self) -> &'static str {
        match self {
            Self::System => "system audio",
            Self::Microphone => "the microphone",
        }
    }

    /// Loopback is a *render* endpoint opened in the capture direction.
    const fn device_direction(self) -> Direction {
        match self {
            Self::System => Direction::Render,
            Self::Microphone => Direction::Capture,
        }
    }
}

pub struct Audio {
    queues: Vec<Arc<Mutex<VecDeque<f32>>>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    /// Set on the first drain, not when the devices open. See `drain`.
    started: Option<Instant>,
    /// Interleaved samples already handed to the encoder.
    emitted: u64,
}

impl std::fmt::Debug for Audio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Audio")
            .field("sources", &self.queues.len())
            .field("emitted", &self.emitted)
            .finish_non_exhaustive()
    }
}

impl Audio {
    /// Returns `None` when neither source is wanted, so the caller can build an
    /// encoder with audio switched off entirely.
    pub fn start(system: bool, microphone: bool) -> Result<Option<Self>, String> {
        let wanted: Vec<Kind> = [(system, Kind::System), (microphone, Kind::Microphone)]
            .into_iter()
            .filter_map(|(on, kind)| on.then_some(kind))
            .collect();
        if wanted.is_empty() {
            return Ok(None);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mut audio = Self {
            queues: Vec::new(),
            stop: Arc::clone(&stop),
            threads: Vec::new(),
            started: None,
            emitted: 0,
        };

        for kind in wanted {
            // Dropping `audio` on the error path stops any source already
            // running, so a failed microphone cannot leave a loopback thread
            // spinning for the life of the process.
            audio.add(kind)?;
        }
        Ok(Some(audio))
    }

    fn add(&mut self, kind: Kind) -> Result<(), String> {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, rx) = mpsc::channel();

        let thread = std::thread::spawn({
            let queue = Arc::clone(&queue);
            let stop = Arc::clone(&self.stop);
            move || match open(kind) {
                Ok(stream) => {
                    // Report success before the read loop, so `start` can fail
                    // fast rather than discovering a dead device later.
                    let _ = tx.send(Ok(()));
                    pump(&stream, &queue, &stop);
                }
                Err(problem) => {
                    let _ = tx.send(Err(problem));
                }
            }
        });

        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                self.queues.push(queue);
                self.threads.push(thread);
                Ok(())
            }
            Ok(Err(problem)) => Err(format!("Could not open {}: {problem}", kind.label())),
            Err(_) => Err(format!("Timed out opening {}.", kind.label())),
        }
    }

    /// Hand over as many samples as elapsed wall-clock time says should exist,
    /// summing the sources and padding with silence where they fall short.
    ///
    /// This is the whole A/V-sync strategy. The encoder timestamps audio from
    /// its cumulative sample count, and WASAPI loopback delivers *nothing*
    /// while the machine is silent. Without padding, every quiet moment would
    /// shorten the audio timeline and pull it permanently out of step with the
    /// video.
    ///
    /// The clock starts on the *first call*, not when the devices were opened.
    /// Capture takes a few hundred milliseconds to spin up, and that gap is
    /// dead time as far as the video track is concerned; measuring from device
    /// open instead made the audio track a fixed ~340 ms longer than the video
    /// and put the whole recording permanently out of lip sync.
    pub fn drain(&mut self) -> Vec<u8> {
        let Some(started) = self.started else {
            self.started = Some(Instant::now());
            // Everything captured while the video pipeline was starting belongs
            // to time the recording does not cover, so it is discarded rather
            // than played back late against the first frames.
            for queue in &self.queues {
                lock(queue).clear();
            }
            return Vec::new();
        };

        let elapsed = started.elapsed().as_secs_f64();
        let due = (elapsed * f64::from(SAMPLE_RATE)) as u64 * u64::from(CHANNELS);
        let Some(deficit) = due.checked_sub(self.emitted).filter(|n| *n > 0) else {
            return Vec::new();
        };

        // ponytail: bounded per call so a long-frozen screen cannot ask for one
        // enormous allocation. The shortfall is not discarded, it is emitted by
        // the following calls, so samples stay contiguous and in sync. If very
        // long gaps ever matter, drain on a timer instead of per frame.
        let count = usize::try_from(deficit)
            .unwrap_or(MAX_QUEUED)
            .min(MAX_QUEUED);

        let mut mixed = vec![0.0f32; count];
        for queue in &self.queues {
            let mut queue = lock(queue);
            for slot in &mut mixed {
                let Some(sample) = queue.pop_front() else {
                    break;
                };
                *slot += sample;
            }
        }
        self.emitted += count as u64;
        to_pcm16(&mixed)
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Sum-and-clamp to interleaved little-endian 16-bit PCM.
///
/// Scaled by 32767 rather than 32768 so that full-scale +1.0 and -1.0 both land
/// inside the representable range instead of wrapping.
fn to_pcm16(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        let scaled = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        bytes.extend_from_slice(&scaled.to_le_bytes());
    }
    bytes
}

struct Stream {
    client: wasapi::AudioClient,
    capture: wasapi::AudioCaptureClient,
    event: wasapi::Handle,
}

fn open(kind: Kind) -> Result<Stream, String> {
    // Every source runs on its own thread and so needs its own apartment.
    let _ = wasapi::initialize_mta().ok();

    let enumerator = wasapi::DeviceEnumerator::new().map_err(|e| e.to_string())?;
    let device = enumerator
        .get_default_device(&kind.device_direction())
        .map_err(|e| e.to_string())?;
    let mut client = device.get_iaudioclient().map_err(|e| e.to_string())?;

    // Float samples make summing two sources trivial. `autoconvert` lets the
    // audio engine resample a 44.1 kHz microphone for us, which is why there is
    // no sample-rate conversion anywhere in this file.
    let format = WaveFormat::new(
        32,
        32,
        &SampleType::Float,
        SAMPLE_RATE as usize,
        CHANNELS as usize,
        None,
    );
    let (_, min_period) = client.get_device_period().map_err(|e| e.to_string())?;
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: min_period,
    };
    client
        .initialize_client(&format, &Direction::Capture, &mode)
        .map_err(|e| e.to_string())?;

    let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
    let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
    client.start_stream().map_err(|e| e.to_string())?;
    Ok(Stream {
        client,
        capture,
        event,
    })
}

fn pump(stream: &Stream, queue: &Mutex<VecDeque<f32>>, stop: &AtomicBool) {
    let mut raw: VecDeque<u8> = VecDeque::new();
    while !stop.load(Ordering::Relaxed) {
        if stream.capture.read_from_device_to_deque(&mut raw).is_err() {
            break;
        }
        if raw.len() >= 4 {
            let mut queue = lock(queue);
            while raw.len() >= 4 {
                let bytes = [
                    raw.pop_front().unwrap_or(0),
                    raw.pop_front().unwrap_or(0),
                    raw.pop_front().unwrap_or(0),
                    raw.pop_front().unwrap_or(0),
                ];
                queue.push_back(f32::from_le_bytes(bytes));
            }
            // Drop oldest rather than grow without bound.
            while queue.len() > MAX_QUEUED {
                queue.pop_front();
            }
        }
        // A timeout is normal, not fatal: an idle output endpoint simply has
        // nothing to report. `drain` covers the gap with silence.
        let _ = stream.event.wait_for_event(200);
    }
    let _ = stream.client.stop_stream();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_full_scale_without_wrapping() {
        // The classic bug here is *32768 turning +1.0 into -32768.
        assert_eq!(to_pcm16(&[1.0]), 32767i16.to_le_bytes());
        assert_eq!(to_pcm16(&[-1.0]), (-32767i16).to_le_bytes());
        assert_eq!(to_pcm16(&[0.0]), 0i16.to_le_bytes());
    }

    #[test]
    fn clamps_summed_sources_instead_of_wrapping() {
        // Two loud sources sum past full scale; the result must saturate.
        assert_eq!(to_pcm16(&[0.8 + 0.9]), 32767i16.to_le_bytes());
        assert_eq!(to_pcm16(&[-0.8 - 0.9]), (-32767i16).to_le_bytes());
    }

    #[test]
    fn emits_interleaved_little_endian_pairs() {
        let bytes = to_pcm16(&[0.5, -0.5]);
        assert_eq!(bytes.len(), 4);
        assert_eq!(i16::from_le_bytes([bytes[0], bytes[1]]), 16383);
        assert_eq!(i16::from_le_bytes([bytes[2], bytes[3]]), -16383);
    }
}
