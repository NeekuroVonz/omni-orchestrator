//! Records the microphone and the computer's own sound, each into its own file.
//!
//! The files hold plain 16-bit samples, 16,000 a second, one channel. Without a header
//! there is nothing to finish, so a recording cut short by a crash can still be read.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, DeviceId, ErrorKind, FromSample, SampleFormat, SizedSample, Stream};
use serde::{Deserialize, Serialize};

/// What Whisper expects.
pub const SAMPLE_RATE: usize = 16_000;
pub const TRACKS: [&str; 2] = ["microphone.pcm", "computer.pcm"];
/// How often to check that the devices are still the ones in use.
const CHECK: Duration = Duration::from_secs(1);
/// A track further behind the clock than this had silence that was never delivered.
const GAP: usize = SAMPLE_RATE / 2;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("choose the microphone, this computer's sound, or both")]
    NoSource,
    #[error("no {0} was found")]
    NoDevice(Source),
    #[error("could not record the {0}: {1}")]
    Device(Source, cpal::Error),
    #[error("could not save the recording: {0}")]
    Io(#[from] std::io::Error),
    #[error("the recorder stopped unexpectedly")]
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSources {
    pub microphone: bool,
    pub computer: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Microphone,
    Computer,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Microphone => "microphone",
            Self::Computer => "sound output",
        })
    }
}

enum Message {
    Samples(Source, Vec<i16>),
    /// The device is gone or changed, so its stream must be opened again.
    Lost(Source),
    Stop,
}

/// The loudest sample since it was last read, from 0 to 1.
#[derive(Default)]
struct Level(AtomicU32);

impl Level {
    fn raise(&self, to: f32) {
        // The bits of positive floats sort in the same order as the floats.
        self.0.fetch_max(to.abs().to_bits(), Ordering::Relaxed);
    }
    fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, Ordering::Relaxed))
    }
}

pub struct Recording {
    levels: Arc<[Level; 2]>,
    problem: Arc<Mutex<Option<String>>>,
    messages: Sender<Message>,
    thread: JoinHandle<()>,
}

impl Recording {
    /// How loud each source has been since the last call: microphone, then computer.
    pub fn levels(&self) -> [f32; 2] {
        [self.levels[0].take(), self.levels[1].take()]
    }

    /// Why nothing more is being saved, if that happened.
    pub fn problem(&self) -> Option<String> {
        lock(&self.problem).clone()
    }

    /// Returns once everything recorded so far is on disk. Blocks briefly.
    pub fn finish(self) {
        let _ = self.messages.send(Message::Stop);
        let _ = self.thread.join();
    }
}

/// Records into `dir` until [`Recording::finish`], or until `limit` is reached. Blocks
/// until the devices are open.
pub fn start(
    dir: &Path,
    sources: AudioSources,
    limit: Option<Duration>,
) -> Result<Recording, AudioError> {
    let wanted: Vec<_> = [
        (sources.microphone, Source::Microphone),
        (sources.computer, Source::Computer),
    ]
    .into_iter()
    .filter_map(|(on, source)| on.then_some(source))
    .collect();
    if wanted.is_empty() {
        return Err(AudioError::NoSource);
    }
    let mut files = Vec::new();
    for source in wanted {
        let file = File::create(dir.join(TRACKS[source as usize]))?;
        files.push((source, BufWriter::new(file)));
    }

    let levels = Arc::<[Level; 2]>::default();
    let problem = Arc::<Mutex<Option<String>>>::default();
    let (messages, received) = channel();
    let (opened, result) = channel();
    let thread = std::thread::Builder::new().name("recorder".into()).spawn({
        let (levels, problem, messages) = (levels.clone(), problem.clone(), messages.clone());
        move || {
            // Streams must be dropped on the thread that made them, so they never leave it.
            let started = Instant::now();
            let mut tracks = Vec::new();
            for (source, file) in files {
                match open(source, &messages, &levels) {
                    Ok(input) => tracks.push(Track {
                        source,
                        file,
                        written: 0,
                        input: Some(input),
                    }),
                    Err(error) => {
                        let _ = opened.send(Err(error));
                        return;
                    }
                }
            }
            let _ = opened.send(Ok(()));
            let end = limit.map(|limit| started + limit);
            if let Err(error) = record(&mut tracks, &received, &messages, &levels, started, end) {
                *lock(&problem) = Some(AudioError::Io(error).to_string());
            }
        }
    })?;
    result.recv().map_err(|_| AudioError::Stopped)??;
    Ok(Recording {
        levels,
        problem,
        messages,
        thread,
    })
}

struct Track {
    source: Source,
    file: BufWriter<File>,
    /// Samples in the file.
    written: usize,
    input: Option<Input>,
}

struct Input {
    device: DeviceId,
    _stream: Stream,
}

fn record(
    tracks: &mut [Track],
    received: &Receiver<Message>,
    messages: &Sender<Message>,
    levels: &Arc<[Level; 2]>,
    started: Instant,
    end: Option<Instant>,
) -> std::io::Result<()> {
    let mut checked = Instant::now();
    while end.is_none_or(|end| Instant::now() < end) {
        match received.recv_timeout(CHECK) {
            Ok(Message::Samples(source, samples)) => {
                if let Some(track) = tracks.iter_mut().find(|track| track.source == source) {
                    track.add(&samples, started.elapsed())?;
                }
            }
            Ok(Message::Lost(source)) => {
                if let Some(track) = tracks.iter_mut().find(|track| track.source == source) {
                    track.input = None;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => break,
        }
        if checked.elapsed() >= CHECK {
            checked = Instant::now();
            for track in tracks.iter_mut() {
                // Follows the user to a headset that is plugged in during the meeting.
                let current = default_device(track.source).and_then(|device| device.id().ok());
                if track.input.as_ref().map(|input| &input.device) != current.as_ref() {
                    track.input = None;
                    track.input = open(track.source, messages, levels).ok();
                }
                // So a crash loses at most a second.
                track.file.flush()?;
            }
        }
    }
    for track in tracks {
        track.input = None;
        track.file.flush()?;
    }
    Ok(())
}

impl Track {
    /// Windows sends nothing while the computer is silent. Filling that in keeps both
    /// tracks in step, so they can be mixed later.
    fn add(&mut self, samples: &[i16], elapsed: Duration) -> std::io::Result<()> {
        let expected = (elapsed.as_secs_f64() * SAMPLE_RATE as f64) as usize;
        let missing = expected.saturating_sub(self.written + samples.len());
        if missing > GAP {
            std::io::copy(
                &mut std::io::Read::take(std::io::repeat(0), missing as u64 * 2),
                &mut self.file,
            )?;
            self.written += missing;
        }
        for sample in samples {
            self.file.write_all(&sample.to_le_bytes())?;
        }
        self.written += samples.len();
        Ok(())
    }
}

fn default_device(source: Source) -> Option<Device> {
    let host = cpal::default_host();
    match source {
        Source::Microphone => host.default_input_device(),
        Source::Computer => host.default_output_device(),
    }
}

fn open(
    source: Source,
    messages: &Sender<Message>,
    levels: &Arc<[Level; 2]>,
) -> Result<Input, AudioError> {
    let device = default_device(source).ok_or(AudioError::NoDevice(source))?;
    let failed = |error| AudioError::Device(source, error);
    // An input stream on an output device records what that device plays.
    let config = match source {
        Source::Microphone => device.default_input_config(),
        Source::Computer => device.default_output_config(),
    }
    .map_err(failed)?;
    let format = config.sample_format();
    let config = config.config();
    let stream = match format {
        SampleFormat::F32 => stream::<f32>(&device, config, source, messages, levels),
        SampleFormat::I16 => stream::<i16>(&device, config, source, messages, levels),
        SampleFormat::I24 => stream::<cpal::I24>(&device, config, source, messages, levels),
        SampleFormat::I32 => stream::<i32>(&device, config, source, messages, levels),
        SampleFormat::U8 => stream::<u8>(&device, config, source, messages, levels),
        _ => Err(ErrorKind::UnsupportedConfig.into()),
    }
    .map_err(failed)?;
    stream.play().map_err(failed)?;
    Ok(Input {
        device: device.id().map_err(failed)?,
        _stream: stream,
    })
}

fn stream<T: SizedSample>(
    device: &Device,
    config: cpal::StreamConfig,
    source: Source,
    messages: &Sender<Message>,
    levels: &Arc<[Level; 2]>,
) -> Result<Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels).max(1);
    let mut resampler = Resampler::new(config.sample_rate);
    let levels = Arc::clone(levels);
    let (samples, lost) = (messages.clone(), messages.clone());
    device.build_input_stream(
        config,
        move |data: &[T], _: &_| {
            let mut output = Vec::with_capacity(data.len() / channels);
            for frame in data.chunks_exact(channels) {
                let sum: f32 = frame.iter().map(|s| s.to_sample::<f32>()).sum();
                let sample = sum / channels as f32;
                levels[source as usize].raise(sample);
                resampler.push(sample, &mut output);
            }
            let _ = samples.send(Message::Samples(source, output));
        },
        move |error| {
            // These do not end the stream.
            let harmless = matches!(
                error.kind(),
                ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged
            );
            if !harmless {
                let _ = lost.send(Message::Lost(source));
            }
        },
        None,
    )
}

/// Turns any sample rate into [`SAMPLE_RATE`] by averaging the sound over each new sample.
// shortcut: averaging lets a little sound above 8 kHz through as noise, which Whisper
// ignores. Use a real filter if recordings are ever played back to people.
struct Resampler {
    /// New samples for each old one.
    ratio: f64,
    /// How much of the next sample is already covered, and its sum so far.
    filled: f64,
    sum: f64,
}

impl Resampler {
    fn new(rate: u32) -> Self {
        Self {
            ratio: SAMPLE_RATE as f64 / f64::from(rate.max(1)),
            filled: 0.0,
            sum: 0.0,
        }
    }

    fn push(&mut self, sample: f32, output: &mut Vec<i16>) {
        let sample = f64::from(sample);
        let mut left = self.ratio;
        while self.filled + left >= 1.0 {
            let part = 1.0 - self.filled;
            let value = self.sum + sample * part;
            output.push((value * f64::from(i16::MAX)) as i16);
            left -= part;
            (self.filled, self.sum) = (0.0, 0.0);
        }
        self.filled += left;
        self.sum += sample * left;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_keeps_length_loudness_and_pitch() {
        for rate in [8_000, 16_000, 44_100, 48_000, 96_000] {
            let mut resampler = Resampler::new(rate);
            let mut output = Vec::new();
            for i in 0..rate {
                let at = f64::from(i) / f64::from(rate);
                let tone = (at * 440.0 * std::f64::consts::TAU).sin() * 0.5;
                resampler.push(tone as f32, &mut output);
            }
            assert!(
                output.len().abs_diff(SAMPLE_RATE) <= 1,
                "{rate}: {}",
                output.len()
            );
            let peak = output.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!((15_000..=16_500).contains(&peak), "{rate}: {peak}");
            let rises = output.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
            assert!((438..=441).contains(&rises), "{rate}: {rises}");
        }
    }

    #[test]
    fn silence_that_was_not_delivered_is_filled_in() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut track = Track {
            source: Source::Computer,
            file: BufWriter::new(file.reopen().unwrap()),
            written: 0,
            input: None,
        };
        // Arrives on time, a little late, and after three silent seconds.
        track.add(&[1; 1_600], Duration::from_millis(100)).unwrap();
        track.add(&[2; 1_600], Duration::from_millis(400)).unwrap();
        track
            .add(&[3; 1_600], Duration::from_millis(3_400))
            .unwrap();
        track.file.flush().unwrap();
        let bytes = std::fs::read(file.path()).unwrap();
        let samples: Vec<_> = bytes.as_chunks::<2>().0.iter().map(|b| b[0]).collect();
        assert_eq!(samples.len(), 54_400);
        assert_eq!(samples[1_600..3_200], [2; 1_600]);
        assert!(samples[3_200..52_800].iter().all(|&s| s == 0));
        assert_eq!(samples[52_800..], [3; 1_600]);
    }

    #[test]
    fn recording_nothing_is_refused() {
        let sources = AudioSources {
            microphone: false,
            computer: false,
        };
        let result = start(Path::new("/nowhere"), sources, None);
        assert!(matches!(result, Err(AudioError::NoSource)));
    }
}
